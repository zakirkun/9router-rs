<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";

  const CLOUD_URL = import.meta.env.VITE_CLOUD_URL;

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl,
    hasActiveProviders = undefined,
    apiKeys,
    activeProviders,
    cloudEnabled,
    initialStatus = undefined,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
  } = $props();

  let droidStatus = $state(untrack(() => initialStatus || null));
  let checkingDroid = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let selectedApiKey = $state("");
  let modelList = $state([]);
  let modelInput = $state("");
  let modalOpen = $state(false);
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let showInstallGuide = $state(false);
  let customBaseUrl = $state("");
  let hasInitializedModel = false;

  const currentBaseUrl = $derived(
    droidStatus?.settings?.customModels?.find((m) => m.id?.startsWith("custom:9Router"))?.baseUrl || ""
  );

  const configStatus = $derived.by(() => {
    if (!droidStatus?.installed) return null;
    // Check for any 9Router model entry (support multi-model: custom:9Router-0, custom:9Router-1, ...)
    const currentConfig = droidStatus.settings?.customModels?.find((m) => m.id?.startsWith("custom:9Router"));
    if (!currentConfig) return "not_configured";
    return matchKnownEndpoint(currentConfig.baseUrl, { tunnelPublicUrl, tailscaleUrl, cloudUrl: cloudEnabled ? CLOUD_URL : null }) ? "configured" : "other";
  });

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) droidStatus = initialStatus;
  });

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!droidStatus) checkDroidStatus();
        fetchModelAliases();
      });
    }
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

  // Pre-fill model list from existing config (supports multi-model)
  $effect(() => {
    const currentStatus = droidStatus;
    if (currentStatus?.installed && !hasInitializedModel) {
      hasInitializedModel = true;
      untrack(() => {
        const existingModels = (currentStatus.settings?.customModels || [])
          .filter((m) => m.id?.startsWith("custom:9Router"))
          .sort((a, b) => (a.index || 0) - (b.index || 0))
          .map((m) => m.model);
        if (existingModels.length > 0) {
          modelList = existingModels;
        } else {
          // Legacy: single model stored as custom:9Router-0
          const legacy = currentStatus.settings?.customModels?.find((m) => m.id === "custom:9Router-0");
          if (legacy?.model) {
            modelList = [legacy.model];
          }
        }
      });
    }
  });

  const checkDroidStatus = async () => {
    checkingDroid = true;
    try {
      const res = await fetch("/api/cli-tools/droid-settings");
      const data = await res.json();
      droidStatus = data;
    } catch (error) {
      droidStatus = { installed: false, error: error.message };
    } finally {
      checkingDroid = false;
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

  const addModel = () => {
    const val = modelInput.trim();
    if (!val || modelList.includes(val)) return;
    modelList = [...modelList, val];
    modelInput = "";
  };

  const removeModel = (id) => {
    modelList = modelList.filter((m) => m !== id);
  };

  const handleModelSelect = (model) => {
    if (!model.value || modelList.includes(model.value)) return;
    modelList = [...modelList, model.value];
    modalOpen = false;
  };

  const handleApplySettings = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);

      const res = await fetch("/api/cli-tools/droid-settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          models: modelList,
          activeModel: modelList[0] || "",
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: "Settings applied successfully!" };
        checkDroidStatus();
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
      const res = await fetch("/api/cli-tools/droid-settings", { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        modelList = [];
        checkDroidStatus();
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

    const settingsContent = {
      customModels: modelList.map((m, i) => ({
        model: m,
        id: `custom:9Router-${i}`,
        index: i,
        baseUrl: getEffectiveBaseUrl(),
        apiKey: keyToUse,
        displayName: m,
        maxOutputTokens: 131072,
        noImageSupport: false,
        provider: "openai",
      })),
    };

    const platform = typeof navigator !== "undefined" && navigator.platform;
    const isWindows = platform?.toLowerCase().includes("win");
    const settingsPath = isWindows
      ? "%USERPROFILE%\\.factory\\settings.json"
      : "~/.factory/settings.json";

    return [
      {
        filename: settingsPath,
        content: JSON.stringify(settingsContent, null, 2),
      },
    ];
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src="/providers/droid.png" alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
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
      {#if checkingDroid}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking Factory Droid CLI...</span>
        </div>
      {/if}

      {#if !checkingDroid && droidStatus && !droidStatus.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">Factory Droid CLI not detected locally</p>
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
                  <code class="block px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs">curl -fsSL https://app.factory.ai/cli | sh</code>
                </div>
                <p class="text-text-muted">After installation, run <code class="px-1 bg-black/5 dark:bg-white/5 rounded">droid</code> to verify.</p>
              </div>
            </div>
          {/if}
        </div>
      {/if}

      {#if !checkingDroid && droidStatus?.installed}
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

          <!-- Current configured -->
          {#if droidStatus?.settings?.customModels?.find((m) => m.id?.startsWith("custom:9Router"))?.baseUrl}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {droidStatus.settings.customModels.find((m) => m.id?.startsWith("custom:9Router")).baseUrl}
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
            <span class="text-xs font-medium text-text-muted sm:text-right">
              Models {#if modelList.length > 0}<span class="text-primary">({modelList.length})</span>{/if}
            </span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="flex-1 flex flex-col gap-1">
              <!-- Model list -->
              {#if modelList.length > 0}
                <div class="flex flex-col gap-0.5 mb-1">
                  {#each modelList as id (id)}
                    <div class="flex items-center gap-1.5 px-2 py-1 bg-bg-secondary rounded border border-border">
                      <span class="flex-1 text-xs font-mono truncate">{id}</span>
                      <button onclick={() => removeModel(id)} class="text-text-muted hover:text-red-500 transition-colors shrink-0" title="Remove">
                        <span class="material-symbols-outlined text-[12px]">close</span>
                      </button>
                    </div>
                  {/each}
                </div>
              {/if}
              <!-- Model input row -->
              <div class="flex items-center gap-1.5">
                <input
                  type="text"
                  value={modelInput}
                  oninput={(e) => (modelInput = e.currentTarget.value)}
                  onkeydown={(e) => { if (e.key === "Enter") { e.preventDefault(); addModel(); } }}
                  placeholder="provider/model-id"
                  class="h-9 w-full min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                />
                <button
                  onclick={() => (modalOpen = true)}
                  disabled={!hasActiveProviders}
                  class={`h-9 rounded-full px-3 border text-xs shrink-0 ${hasActiveProviders ? "bg-surface border-border hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
                >
                  Select
                </button>
                <button onclick={addModel} disabled={!modelInput.trim()} class="h-9 rounded-full px-3 border lg-inset hover:border-brand-500 text-xs shrink-0 disabled:opacity-50" title="Add model">
                  <span class="material-symbols-outlined text-[14px]">add</span>
                </button>
              </div>
            </div>
          </div>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
          <Button variant="primary" size="md" onclick={handleApplySettings} disabled={modelList.length === 0} loading={applying}>
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleResetSettings} disabled={!droidStatus?.has9Router} loading={restoring}>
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
      onClose={() => (modalOpen = false)}
      onSelect={handleModelSelect}
      selectedModel={null}
      {activeProviders}
      {modelAliases}
      title="Select Model for Factory Droid"
    />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="Factory Droid - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
