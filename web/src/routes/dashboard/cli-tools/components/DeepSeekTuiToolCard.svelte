<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";

  const ENDPOINT = "/api/cli-tools/deepseek-tui-settings";

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl = undefined,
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

  let deepseekStatus = $state(untrack(() => initialStatus || null));
  let checking = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let selectedApiKey = $state("");
  let selectedModel = $state("");
  let modalOpen = $state(false);
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let hasInitializedModel = false;

  const currentBaseUrl = $derived(deepseekStatus?.settings?.["providers.openai"]?.base_url || "");

  const configStatus = $derived.by(() => {
    if (!deepseekStatus?.installed) return null;
    const openaiSection = deepseekStatus.settings?.["providers.openai"];
    if (!openaiSection?.base_url) return "not_configured";
    if (matchKnownEndpoint(openaiSection.base_url, { tunnelPublicUrl, tailscaleUrl })) return "configured";
    return "other";
  });

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) deepseekStatus = initialStatus;
  });

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!deepseekStatus) checkStatus();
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

  $effect(() => {
    const currentStatus = deepseekStatus;
    if (currentStatus?.installed && !hasInitializedModel) {
      hasInitializedModel = true;
      untrack(() => {
        const openaiSection = currentStatus.settings?.["providers.openai"];
        if (openaiSection?.model) selectedModel = openaiSection.model;
      });
    }
  });

  const checkStatus = async () => {
    checking = true;
    try {
      const res = await fetch(ENDPOINT);
      const data = await res.json();
      deepseekStatus = data;
    } catch (error) {
      deepseekStatus = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  const normalizeLocalhost = (url) => url.replace("://localhost", "://127.0.0.1");

  const getLocalBaseUrl = () => {
    if (typeof window !== "undefined") {
      return normalizeLocalhost(window.location.origin);
    }
    return "http://127.0.0.1:20128";
  };

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || getLocalBaseUrl();
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const handleApply = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);

      const res = await fetch(ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          model: selectedModel,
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
      const res = await fetch(ENDPOINT, { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        selectedModel = "";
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

  const handleModelSelect = (model) => {
    selectedModel = model.value;
    modalOpen = false;
  };

  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");

    const tomlContent = `[providers.openai]
base_url = "${getEffectiveBaseUrl()}"
api_key = "${keyToUse}"
model = "${selectedModel || "provider/model-id"}"
`;

    return [
      { filename: "~/.deepseek/config.toml", content: tomlContent },
    ];
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src={tool.image || "/providers/deepseek-tui.png"} alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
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
          <span>Checking DeepSeek TUI...</span>
        </div>
      {/if}

      {#if !checking && deepseekStatus && !deepseekStatus.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">DeepSeek TUI not detected locally</p>
                <p class="text-sm text-text-muted mt-1">Install via npm:</p>
                <code class="block mt-2 p-2 bg-black/20 rounded text-xs font-mono">npm install -g deepseek-tui</code>
                <p class="text-sm text-text-muted mt-2">Manual configuration is still available if 9router is deployed on a remote server.</p>
              </div>
            </div>
            <div class="flex items-center gap-2 pl-9">
              <Button variant="secondary" size="sm" onclick={() => (showManualConfigModal = true)} class="!bg-yellow-500/20 !border-yellow-500/40 !text-yellow-700 dark:!text-yellow-300 hover:!bg-yellow-500/30">
                <span class="material-symbols-outlined text-[18px] mr-1">content_copy</span>
                Manual Config
              </Button>
            </div>
          </div>
        </div>
      {/if}

      {#if !checking && deepseekStatus?.installed}
        <div class="flex flex-col gap-2">
          {#if tool.notes && tool.notes.length > 0}
            <div class="flex flex-col gap-2 mb-2">
              {#each tool.notes as note, idx (idx)}
                <div class={`flex items-start gap-2 p-2 rounded text-xs ${
                  note.type === "warning" ? "bg-yellow-500/10 text-yellow-600 dark:text-yellow-400" :
                  note.type === "error" ? "bg-red-500/10 text-red-600 dark:text-red-400" :
                  "bg-blue-500/10 text-blue-600 dark:text-blue-400"
                }`}>
                  <span class="material-symbols-outlined text-[14px] mt-0.5">
                    {note.type === "warning" ? "warning" : note.type === "error" ? "error" : "info"}
                  </span>
                  <span>{note.text}</span>
                </div>
              {/each}
            </div>
          {/if}

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <BaseUrlSelect
              value={customBaseUrl || getEffectiveBaseUrl()}
              onChange={(v) => (customBaseUrl = v)}
              requiresExternalUrl={tool.requiresExternalUrl}
              {tunnelEnabled}
              {tunnelPublicUrl}
              {tailscaleEnabled}
              {tailscaleUrl}
              currentUrl={currentBaseUrl}
            />
          </div>

          {#if deepseekStatus?.settings?.["providers.openai"]?.base_url}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {deepseekStatus.settings["providers.openai"].base_url}
              </span>
            </div>
          {/if}

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Default Model</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="relative w-full min-w-0">
              <input type="text" value={selectedModel} oninput={(e) => (selectedModel = e.currentTarget.value)} placeholder="provider/model-id" class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25" />
              {#if selectedModel}
                <button onclick={() => (selectedModel = "")} class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500" title="Clear"><span class="material-symbols-outlined" style="font-size: 14px">close</span></button>
              {/if}
            </div>
            <button onclick={() => (modalOpen = true)} disabled={!hasActiveProviders} class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${hasActiveProviders ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>Select</button>
          </div>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
          <Button variant="primary" size="md" onclick={handleApply} disabled={!selectedModel} loading={applying}>
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleReset} disabled={!deepseekStatus?.has9Router} loading={restoring}>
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
      {selectedModel}
      {activeProviders}
      {modelAliases}
      title="Select Model for DeepSeek TUI"
    />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="DeepSeek TUI - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
