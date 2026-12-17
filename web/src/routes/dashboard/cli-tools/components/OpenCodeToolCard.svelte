<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl,
    apiKeys,
    activeProviders,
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
  let selectedApiKey = $state("");
  let selectedModel = $state("");
  let subagentModel = $state("");
  let modalOpen = $state(false);
  let subagentModalOpen = $state(false);
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let selectedModels = $state([]);
  let activeModel = $state("");

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) status = initialStatus;
  });

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!status) checkStatus();
        fetchModelAliases();
      });
    }
  });

  // Sync models from existing config
  $effect(() => {
    const currentStatus = status;
    untrack(() => {
      if (currentStatus?.opencode?.models) {
        selectedModels = currentStatus.opencode.models;
      }
      if (currentStatus?.opencode?.activeModel) {
        activeModel = currentStatus.opencode.activeModel;
      }

      // Parse subagent settings from agent.explorer if exists
      if (currentStatus?.config?.agent?.explorer?.model?.startsWith("9router/")) {
        subagentModel = currentStatus.config.agent.explorer.model.replace("9router/", "");
      }
    });
  });

  const fetchModelAliases = async () => {
    try {
      const res = await fetch("/api/models/alias");
      const data = await res.json();
      if (res.ok) modelAliases = data.aliases || {};
    } catch (error) {
      console.log("Error fetching model aliases:", error);
    }
  };

  const saveModels = async (models) => {
    try {
      const keyToUse = (selectedApiKey && selectedApiKey.trim())
        ? selectedApiKey
        : (!cloudEnabled ? "sk_9router" : selectedApiKey);
      const validActiveModel = models.includes(activeModel) ? activeModel : (models[0] || "");
      await fetch("/api/cli-tools/opencode-settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          models,
          activeModel: validActiveModel,
          subagentModel,
        }),
      });
    } catch (error) {
      console.log("Error saving models:", error);
    }
  };

  const currentBaseUrl = $derived(status?.config?.provider?.["9router"]?.options?.baseURL || "");

  const configStatus = $derived.by(() => {
    if (!status?.installed) return null;
    if (!status.config) return "not_configured";
    if (!status.has9Router) return "not_configured";
    const url = status.config?.provider?.["9router"]?.options?.baseURL || "";
    return matchKnownEndpoint(url, { tunnelPublicUrl, tailscaleUrl }) ? "configured" : "other";
  });

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || baseUrl;
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const getDisplayUrl = () => customBaseUrl || `${baseUrl}/v1`;

  const checkStatus = async () => {
    checking = true;
    try {
      const res = await fetch("/api/cli-tools/opencode-settings");
      const data = await res.json();
      status = data;
    } catch (error) {
      status = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  const handleApply = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = (selectedApiKey && selectedApiKey.trim())
        ? selectedApiKey
        : (!cloudEnabled ? "sk_9router" : selectedApiKey);

      const res = await fetch("/api/cli-tools/opencode-settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          models: selectedModels,
          activeModel: activeModel === "" ? "" : (activeModel || selectedModels[0]),
          subagentModel: subagentModel
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: "Settings applied successfully!" };
        checkStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to apply settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applying = false;
    }
  };

  const handleReset = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch("/api/cli-tools/opencode-settings", { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        selectedModel = "";
        subagentModel = "";
        selectedModels = [];
        activeModel = "";
        checkStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to reset settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      restoring = false;
    }
  };

  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");

    const modelsToShow = selectedModels.length > 0 ? selectedModels : ["provider/model-id"];
    const activeModelToShow = activeModel || selectedModels[0] || modelsToShow[0];
    const effectiveSubagentModel = subagentModel || activeModelToShow;

    const modelsObj = {};
    modelsToShow.forEach((m) => {
      modelsObj[m] = { name: m, modalities: { input: ["text", "image"], output: ["text"] } };
    });

    return [{
      filename: "~/.config/opencode/opencode.json",
      content: JSON.stringify({
        provider: {
          "9router": {
            npm: "@ai-sdk/openai-compatible",
            options: { baseURL: getEffectiveBaseUrl(), apiKey: keyToUse },
            models: modelsObj,
          },
        },
        model: `9router/${activeModelToShow}`,
        agent: {
          explorer: {
            description: "Fast explorer subagent for codebase exploration",
            mode: "subagent",
            model: `9router/${effectiveSubagentModel}`
          }
        }
      }, null, 2),
    }];
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src="/providers/opencode.png" alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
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
      {#if checking}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking OpenCode CLI...</span>
        </div>
      {/if}

      {#if !checking && status && !status.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">OpenCode CLI not detected locally</p>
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
                  <p class="text-text-muted mb-1">macOS / Linux:</p>
                  <code class="block px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs">npm install -g opencode-ai</code>
                </div>
                <p class="text-text-muted">After installation, run <code class="px-1 bg-black/5 dark:bg-white/5 rounded">opencode</code> to verify.</p>
              </div>
            </div>
          {/if}
        </div>
      {/if}

      {#if !checking && status?.installed}
        <div class="flex flex-col gap-2">
          <!-- Current base URL -->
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

          <!-- Current configured -->
          {#if status?.config?.provider?.["9router"]?.options?.baseURL}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {status.config.provider["9router"].options.baseURL}
              </span>
            </div>
          {/if}

          <!-- API Key -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <!-- Models -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Models</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="flex-1 flex flex-col gap-2">
              <div class="flex flex-wrap items-center gap-1.5 min-h-9 px-3 py-1.5 lg-inset rounded-[18px]">
                {#if selectedModels.length === 0}
                  <span class="text-xs text-text-muted">No models selected</span>
                {:else}
                  {#each selectedModels as model (model)}
                    <!-- svelte-ignore a11y_click_events_have_key_events -->
                    <!-- svelte-ignore a11y_no_static_element_interactions -->
                    <span
                      onclick={async () => {
                        if (model === activeModel) {
                          try {
                            const res = await fetch("/api/cli-tools/opencode-settings", {
                              method: "PATCH",
                              headers: { "Content-Type": "application/json" },
                              body: JSON.stringify({ clearActiveModel: true }),
                            });
                            if (res.ok) {
                              activeModel = "";
                              checkStatus();
                            }
                          } catch (error) {
                            console.log("Error clearing active model:", error);
                          }
                        } else {
                          activeModel = model;
                        }
                      }}
                      class={`inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-xs cursor-pointer transition-colors ${
                        model === activeModel
                          ? "bg-brand-500/10 text-primary border border-brand-500"
                          : "bg-black/5 dark:bg-white/5 text-text-muted border border-transparent hover:border-border"
                      }`}
                      title={model === activeModel ? "Click to clear active model" : "Click to set as active"}
                    >
                      {#if model === activeModel}
                        <span class="material-symbols-outlined text-[10px]">star</span>
                      {/if}
                      {model}
                      <button
                        onclick={async (e) => {
                          e.stopPropagation();
                          try {
                            const res = await fetch(`/api/cli-tools/opencode-settings?model=${encodeURIComponent(model)}`, { method: "DELETE" });
                            if (res.ok) {
                              const newModels = selectedModels.filter((m) => m !== model);
                              selectedModels = newModels;
                              if (activeModel === model) {
                                activeModel = "";
                              }
                              checkStatus();
                            }
                          } catch (error) {
                            console.log("Error removing model:", error);
                          }
                        }}
                        class="ml-0.5 hover:text-red-500"
                      >
                        <span class="material-symbols-outlined text-[12px]">close</span>
                      </button>
                    </span>
                  {/each}
                {/if}
              </div>
              <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
                <button onclick={() => (modalOpen = true)} disabled={!activeProviders?.length} class={`h-9 rounded-full px-3 border text-xs transition-colors ${activeProviders?.length ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>Add Model</button>
                <span class="text-xs text-text-muted">
                  {#if selectedModels.length > 0 && activeModel}
                    Active: <span class="text-primary">{activeModel}</span>
                  {:else if selectedModels.length > 0}
                    <span class="text-yellow-500">Click a model to set/clear active</span>
                  {:else}
                    Select models to add
                  {/if}
                </span>
              </div>
            </div>
          </div>

          <!-- Subagent Model -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Subagent Model</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <input
              type="text"
              value={subagentModel}
              oninput={(e) => (subagentModel = e.currentTarget.value)}
              placeholder={selectedModel || "provider/model-id (defaults to main model)"}
              class="h-9 w-full min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
            />
            <button
              onclick={() => (subagentModalOpen = true)}
              disabled={!activeProviders?.length}
              class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${activeProviders?.length ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
            >
              Select Model
            </button>
            {#if subagentModel}
              <button
                onclick={() => (subagentModel = "")}
                class="p-1 text-text-muted hover:text-red-500 rounded transition-colors"
                title="Clear (will use main model)"
              >
                <span class="material-symbols-outlined" style="font-size: 14px">close</span>
              </button>
            {/if}
          </div>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
          <Button variant="primary" size="md" onclick={handleApply} disabled={selectedModels.length === 0} loading={applying}>
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleReset} disabled={!status.has9Router} loading={restoring}>
            <span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset
          </Button>
          <Button variant="ghost" size="md" onclick={() => (showManualConfigModal = true)}>
            <span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config
          </Button>
        </div>
      {/if}
    </div>
  {/if}

  {#if modalOpen}
    <ModelSelectModal
      isOpen={modalOpen}
      onClose={() => {
        modalOpen = false;
        saveModels(selectedModels);
      }}
      onSelect={(model) => {
        if (!selectedModels.includes(model.value)) {
          selectedModels = [...selectedModels, model.value];
          if (!activeModel) activeModel = model.value;
        }
      }}
      onDeselect={(model) => {
        const remaining = selectedModels.filter((m) => m !== model.value);
        selectedModels = remaining;
        if (activeModel === model.value) {
          activeModel = remaining[0] || "";
        }
      }}
      selectedModel={null}
      {activeProviders}
      {modelAliases}
      addedModelValues={selectedModels}
      closeOnSelect={false}
      title="Add Model for OpenCode"
    />
  {/if}

  {#if subagentModalOpen}
    <ModelSelectModal
      isOpen={subagentModalOpen}
      onClose={() => (subagentModalOpen = false)}
      onSelect={(model) => { subagentModel = model.value; subagentModalOpen = false; }}
      selectedModel={subagentModel}
      {activeProviders}
      {modelAliases}
      title="Select Subagent Model for OpenCode"
    />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="OpenCode - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
