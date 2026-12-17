<script>
  import { onMount, untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal, Tooltip } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";
  import { stripModelContextMarker } from "open-sse/utils/modelMarkers.js";
  import { claudeCompactConfig, isValidClaudeCompactModel } from "$lib/shared/constants/cliTools";

  const CLOUD_URL = import.meta.env.VITE_CLOUD_URL;
  const COMPACT_MODEL = { alias: "compact", name: "Compact Model", placeholder: "Default (same as chat)" };

  // Auto-compact window presets (CLAUDE_CODE_AUTO_COMPACT_WINDOW, valid 100K–1M).
  // UI shows the round number; the value written is nudged down 2K to stay safely
  // under the upstream hard cap.
  const CONTEXT_OPTIONS = [
    { label: "Default", value: "" },
    { label: "200K", value: "198000" },
    { label: "300K", value: "298000" },
    { label: "500K", value: "498000" },
    { label: "700K", value: "698000" },
  ];

  // Claude Code assumes a model's window is 200K unless the name carries the `[1m]`
  // marker, which is why the 1M auto-compact preset only takes effect once the
  // marker is applied.

  let {
    tool,
    isExpanded,
    onToggle,
    activeProviders,
    modelMappings,
    onModelMappingChange,
    baseUrl,
    hasActiveProviders,
    apiKeys,
    cloudEnabled,
    initialStatus = undefined,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
  } = $props();

  let claudeStatus = $state(untrack(() => initialStatus) || null);
  let checkingClaude = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let showInstallGuide = $state(false);
  let modalOpen = $state(false);
  let currentEditingAlias = $state(null);
  let selectedApiKey = $state("");
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let ccFilterNaming = $state(false);
  let exaMcpEnabled = $state(false);
  let autoCompactWindow = $state("");
  let oneMContext = $state(false);
  let hasInitializedModels = false;

  // Claude Code only string-matches the marker against the model name, so it
  // applies to any id — the user decides which models are worth declaring as 1M.
  // Stripping first keeps repeated toggles from stacking `[1m][1m]`.
  const withContextMarker = (value, enabled) => {
    const { model } = stripModelContextMarker(value);
    return enabled ? `${model}[1m]` : model;
  };

  // Rewrite the mappings in place on toggle, so the inputs show what will be
  // written without waiting for Apply.
  const handleOneMContextToggle = (enabled) => {
    oneMContext = enabled;
    tool.defaultModels.forEach((model) => {
      const current = modelMappings[model.alias];
      if (current) onModelMappingChange(model.alias, withContextMarker(current, enabled));
    });
  };

  const currentBaseUrl = $derived(claudeStatus?.settings?.env?.ANTHROPIC_BASE_URL || "");

  const configStatus = $derived.by(() => {
    if (!claudeStatus?.installed) return null;
    const currentUrl = claudeStatus.settings?.env?.ANTHROPIC_BASE_URL;
    if (!currentUrl) return "not_configured";
    if (matchKnownEndpoint(currentUrl, { tunnelPublicUrl, tailscaleUrl, cloudUrl: cloudEnabled ? CLOUD_URL : null })) return "configured";
    return "other";
  });

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) {
      claudeStatus = initialStatus;
      exaMcpEnabled = !!initialStatus.exaMcpEnabled;
    }
  });

  $effect(() => {
    const v = claudeStatus?.settings?.env?.CLAUDE_CODE_AUTO_COMPACT_WINDOW;
    autoCompactWindow = v || "";
  });

  $effect(() => {
    const env = claudeStatus?.settings?.env;
    if (!env) return;
    oneMContext = tool.defaultModels.some((model) => env[model.envKey]?.endsWith("[1m]"));
  });

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!claudeStatus) checkClaudeStatus();
        fetchModelAliases();
      });
    }
  });

  onMount(() => {
    fetch("/api/settings").then((r) => r.json()).then((data) => {
      ccFilterNaming = !!data.ccFilterNaming;
    }).catch(() => {});
  });

  const handleCcFilterNamingToggle = async (e) => {
    const value = e.currentTarget.checked;
    ccFilterNaming = value;
    await fetch("/api/settings", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ccFilterNaming: value }),
    }).catch(() => {});
  };

  const fetchModelAliases = async () => {
    try {
      const res = await fetch("/api/models/alias");
      const data = await res.json();
      if (res.ok) modelAliases = data.aliases || {};
    } catch (error) {
      console.log("Error fetching model aliases:", error);
    }
  };

  $effect(() => {
    const currentStatus = claudeStatus;
    const _keys = apiKeys;
    const defaultModels = tool.defaultModels;
    const onChange = onModelMappingChange;
    if (currentStatus?.installed && !hasInitializedModels) {
      hasInitializedModels = true;
      untrack(() => {
        const env = currentStatus.settings?.env || {};

        defaultModels.forEach((model) => {
          if (model.envKey) {
            // Kept verbatim (marker included) so the input matches what is on disk;
            // withContextMarker strips before appending, so re-applying cannot double it.
            const value = env[model.envKey] || model.defaultValue || "";
            // Only sync initial values from file once
            if (value) {
              onChange(model.alias, value);
            }
          }
        });
        onChange(COMPACT_MODEL.alias, currentStatus.compactModel || "");
        // Restore key from settings.json; ApiKeySelect matches it against saved presets
        const tokenFromFile = env.ANTHROPIC_AUTH_TOKEN;
        if (tokenFromFile) {
          selectedApiKey = tokenFromFile;
        }
      });
    }
  });

  const checkClaudeStatus = async () => {
    checkingClaude = true;
    try {
      const res = await fetch("/api/cli-tools/claude-settings");
      const data = await res.json();
      claudeStatus = data;
      exaMcpEnabled = !!data.exaMcpEnabled;
    } catch (error) {
      claudeStatus = { installed: false, error: error.message };
    } finally {
      checkingClaude = false;
    }
  };

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || baseUrl;
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const getDisplayUrl = () => {
    const url = customBaseUrl || baseUrl;
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const compactModel = $derived(modelMappings[COMPACT_MODEL.alias]?.trim() || "");
  const invalidCompactModel = $derived(compactModel !== "" && !isValidClaudeCompactModel(compactModel));

  const buildEnv = (key) => {
    const env = { ANTHROPIC_BASE_URL: getEffectiveBaseUrl() };
    if (key) env.ANTHROPIC_AUTH_TOKEN = key;
    tool.defaultModels.forEach((model) => {
      const targetModel = modelMappings[model.alias];
      if (targetModel && model.envKey) env[model.envKey] = targetModel;
    });
    if (autoCompactWindow) env.CLAUDE_CODE_AUTO_COMPACT_WINDOW = autoCompactWindow;
    return env;
  };

  const handleApplySettings = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);
      const env = buildEnv(keyToUse);
      const res = await fetch("/api/cli-tools/claude-settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ env, exaMcpEnabled, autoCompactWindow, compactModel }),
      });
      const data = await res.json();
      if (res.ok) {
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        const restart = compactModel !== (claudeStatus?.compactModel || "");
        message = { type: "success", text: restart ? "Settings applied. Restart Claude Code for the Compact Model change." : "Settings applied successfully!" };
        await checkClaudeStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to apply settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applying = false;
    }
  };

  const handleResetSettings = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch("/api/cli-tools/claude-settings", { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        tool.defaultModels.forEach((model) => onModelMappingChange(model.alias, model.defaultValue || ""));
        onModelMappingChange(COMPACT_MODEL.alias, "");
        await checkClaudeStatus();
        selectedApiKey = "";
        exaMcpEnabled = false;
        autoCompactWindow = "";
        oneMContext = false;
      } else {
        message = { type: "error", text: data.error || "Failed to reset settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      restoring = false;
    }
  };

  const openModelSelector = (alias) => {
    currentEditingAlias = alias;
    modalOpen = true;
  };

  const handleModelSelect = (model) => {
    if (currentEditingAlias) onModelMappingChange(currentEditingAlias, model.value);
  };

  // Generate settings.json content for manual copy
  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");
    const compact = compactModel && !invalidCompactModel
      ? claudeCompactConfig(compactModel, claudeStatus?.settings || {})
      : {};
    const env = { ...buildEnv(keyToUse), ...compact.env };

    return [
      {
        filename: "~/.claude/settings.json",
        content: JSON.stringify({ hasCompletedOnboarding: true, ...compact, env }, null, 2),
      },
    ];
  };

  const allModels = $derived([...tool.defaultModels, COMPACT_MODEL]);
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src="/providers/claude.png" alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
      </div>
      <div class="min-w-0">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if configStatus === "configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-green-500/10 text-green-600 dark:text-green-400 rounded-full">Connected</span>
          {/if}
          {#if configStatus === "not_configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-yellow-500/10 text-yellow-600 dark:text-yellow-400 rounded-full">Not configured</span>
          {/if}
          {#if configStatus === "other"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-blue-500/10 text-blue-600 dark:text-blue-400 rounded-full">Other</span>
          {/if}
        </div>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>expand_more</span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      {#if checkingClaude}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking Claude CLI...</span>
        </div>
      {/if}

      {#if !checkingClaude && claudeStatus && !claudeStatus.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">Claude CLI not detected locally</p>
                <p class="text-sm text-text-muted">Manual configuration is still available if 9router is deployed on a remote server.</p>
              </div>
            </div>
            <div class="flex items-center gap-2 pl-9">
              <Button variant="secondary" size="sm" onclick={() => (showManualConfigModal = true)} class="!bg-yellow-500/20 !border-yellow-500/40 !text-yellow-700 dark:!text-yellow-300 hover:!bg-yellow-500/30">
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
                  <p class="text-text-muted mb-1">macOS / Linux / Windows:</p>
                  <code class="block px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs">npm install -g @anthropic-ai/claude-code</code>
                </div>
                <p class="text-text-muted">After installation, run <code class="px-1 bg-black/5 dark:bg-white/5 rounded">claude</code> to verify.</p>
              </div>
            </div>
          {/if}
        </div>
      {/if}

      {#if !checkingClaude && claudeStatus?.installed}
        <div class="flex flex-col gap-2">
          <!-- Endpoint (selector) -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <BaseUrlSelect
              value={customBaseUrl || getDisplayUrl()}
              onChange={(v) => (customBaseUrl = v)}
              requiresExternalUrl={tool.requiresExternalUrl}
              {tunnelEnabled}
              {tunnelPublicUrl}
              {tailscaleEnabled}
              {tailscaleUrl}
              currentUrl={currentBaseUrl}
            />
          </div>

          <!-- API Key -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <!-- Model Mappings -->
          {#each allModels as model (model.alias)}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <label for={`claude-${model.alias}`} class="text-xs font-medium text-text-muted sm:text-right">{model.name}</label>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <div class="flex items-center gap-2 min-w-0">
                <div class="relative flex-1 min-w-0">
                  <input
                    id={`claude-${model.alias}`}
                    type="text"
                    value={modelMappings[model.alias] || ""}
                    oninput={(e) => onModelMappingChange(model.alias, e.currentTarget.value)}
                    placeholder={model.placeholder || "provider/model-id"}
                    aria-invalid={model === COMPACT_MODEL && invalidCompactModel}
                    class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                  />
                  {#if modelMappings[model.alias]}
                    <button
                      onclick={() => onModelMappingChange(model.alias, "")}
                      class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                      title="Clear"
                    >
                      <span class="material-symbols-outlined" style="font-size: 14px">close</span>
                    </button>
                  {/if}
                </div>
                <button
                  onclick={() => openModelSelector(model.alias)}
                  disabled={!hasActiveProviders}
                  class={`h-9 rounded-full px-3 text-xs transition-colors whitespace-nowrap shrink-0 ${
                    hasActiveProviders
                      ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer"
                      : "lg-inset opacity-50 cursor-not-allowed"
                  }`}
                >
                  Select
                </button>
              </div>
            </div>
          {/each}

          {#if compactModel}
            <p class={`text-xs sm:pl-[10rem] ${invalidCompactModel ? "text-red-500" : "text-text-muted"}`} role={invalidCompactModel ? "alert" : undefined}>
              {invalidCompactModel
                ? "Enter a valid model ID or combo name."
                : "Claude Code 2.1.273+ sends the conversation to this model for compaction. Choose a trusted model with enough context. Background precomputation will be disabled."}
            </p>
          {/if}

          <!-- Auto-compact window -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Auto-compact</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <select value={autoCompactWindow} onchange={(e) => (autoCompactWindow = e.currentTarget.value)} class="h-9 w-full min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25">
              {#each CONTEXT_OPTIONS as opt (opt.label)}
                <option value={opt.value}>{opt.label}</option>
              {/each}
            </select>
          </div>

          <!-- 1M context -->
          <div class="flex flex-wrap items-center justify-between gap-1.5 sm:grid sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">1M context</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <label class="flex items-center gap-1.5 cursor-pointer select-none">
              <input type="checkbox" checked={oneMContext} onchange={(e) => handleOneMContextToggle(e.currentTarget.checked)} class="w-3.5 h-3.5 accent-primary cursor-pointer shrink-0" />
              <span class="text-xs text-text-muted">Append [1m] to the model name</span>
              <Tooltip text="Claude Code otherwise assumes a 200K window, which clamps the auto-compact window above. Applied to every mapped model — only enable it for models that really accept 1M.">
                <span class="material-symbols-outlined text-text-muted cursor-help" style="font-size: 14px">info</span>
              </Tooltip>
            </label>
          </div>

          <!-- CC Filter Naming -->
          <div class="flex flex-wrap items-center justify-between gap-1.5 sm:grid sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Filter naming</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <label class="flex items-center gap-1.5 cursor-pointer select-none">
              <input type="checkbox" checked={ccFilterNaming} onchange={handleCcFilterNamingToggle} class="w-3.5 h-3.5 accent-primary cursor-pointer shrink-0" />
              <span class="text-xs text-text-muted">Filter naming requests</span>
              <Tooltip text="Intercepts Claude Code's topic-naming requests and returns a fake response locally, saving API tokens.">
                <span class="material-symbols-outlined text-text-muted cursor-help" style="font-size: 14px">info</span>
              </Tooltip>
            </label>
          </div>

          <!-- Exa MCP — ~/.claude.json mcpServers (not settings.json) -->
          <div class="flex flex-wrap items-center justify-between gap-1.5 sm:grid sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Web Search</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <label class="flex items-center gap-1.5 cursor-pointer select-none">
              <input type="checkbox" checked={exaMcpEnabled} onchange={(e) => (exaMcpEnabled = e.currentTarget.checked)} class="w-3.5 h-3.5 accent-primary cursor-pointer shrink-0" />
              <span class="text-xs text-text-muted">Exa MCP</span>
              <Tooltip text="Injects Exa MCP into ~/.claude.json so non-Claude models gain web search. Restart Claude Code after Apply.">
                <span class="material-symbols-outlined text-text-muted cursor-help" style="font-size: 14px">info</span>
              </Tooltip>
            </label>
          </div>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="flex flex-wrap items-center gap-2">
          <Button variant="primary" size="md" onclick={handleApplySettings} disabled={!hasActiveProviders || invalidCompactModel || restoring} loading={applying}>
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleResetSettings} disabled={!claudeStatus?.has9Router || applying} loading={restoring}>
            <span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset
          </Button>
          <Button variant="ghost" size="md" disabled={invalidCompactModel} onclick={() => (showManualConfigModal = true)}>
            <span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config
          </Button>
        </div>
      {/if}
    </div>
  {/if}

  {#if modalOpen}
    <ModelSelectModal isOpen={modalOpen} onClose={() => (modalOpen = false)} onSelect={handleModelSelect} selectedModel={currentEditingAlias ? modelMappings[currentEditingAlias] : null} {activeProviders} {modelAliases} title={`Select model for ${currentEditingAlias}`} />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="Claude CLI - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
