<script>
  import { onMount, untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import { getCurrentCodexProviderSettings, deriveProfileNameFromModel } from "./codexConfig.js";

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

  let codexStatus = $state(untrack(() => initialStatus) || null);
  let checkingCodex = $state(false);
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
  let profiles = $state([]);
  let aliasInput = $state("");
  let modelInput = $state("");
  let profileModalOpen = $state(false);
  let creatingProfile = $state(false);
  let deletingProfile = $state(null);
  let copiedCommand = $state("");

  onMount(() => {
    fetchProfiles();
  });

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey && !codexStatus?.config) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) codexStatus = initialStatus;
  });

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!codexStatus) checkCodexStatus();
        fetchModelAliases();
        fetchProfiles();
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

  const fetchProfiles = async () => {
    try {
      const res = await fetch("/api/cli-tools/codex-profiles");
      const data = await res.json();
      if (res.ok) profiles = data.profiles || [];
    } catch (error) {
      console.log("Error fetching codex profiles:", error);
    }
  };

  const handleModelSelectForAlias = (model) => {
    profileModalOpen = false;
    const selectedModelId = model?.value || model?.id;
    if (!selectedModelId) return;

    modelInput = selectedModelId;
    const providerName = model?.provider || (selectedModelId.includes("/") ? selectedModelId.split("/")[0] : selectedModelId);
    const existingNames = profiles.map((p) => p.name);
    aliasInput = deriveProfileNameFromModel(providerName, existingNames);
  };

  const handleAddProfileWithAlias = async () => {
    const cleanAlias = aliasInput.trim().toLowerCase().replace(/[^a-z0-9_-]/g, "");
    const cleanModel = modelInput.trim();
    if (!cleanAlias || !cleanModel) return;

    creatingProfile = true;
    try {
      const res = await fetch("/api/cli-tools/codex-profiles", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: cleanAlias,
          model: cleanModel,
        }),
      });
      const data = await res.json();
      if (res.ok) {
        aliasInput = "";
        modelInput = "";
        fetchProfiles();
      } else {
        message = { type: "error", text: data.error || "Failed to add model" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      creatingProfile = false;
    }
  };

  const handleDeleteProfile = async (name) => {
    deletingProfile = name;
    try {
      const res = await fetch("/api/cli-tools/codex-profiles", {
        method: "DELETE",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name }),
      });
      if (res.ok) fetchProfiles();
    } catch (error) {
      console.log("Error deleting codex profile:", error);
    } finally {
      deletingProfile = null;
    }
  };

  const handleCopyCommand = async (cmd) => {
    try {
      await navigator.clipboard.writeText(cmd);
      copiedCommand = cmd;
      setTimeout(() => (copiedCommand = ""), 2000);
    } catch (e) {
      console.log("Copy failed", e);
    }
  };

  // Sync only when config content changes so local form edits are retained.
  $effect(() => {
    const config = codexStatus?.config;
    if (config) {
      untrack(() => {
        const { baseUrl: cfgBaseUrl, apiKey } = getCurrentCodexProviderSettings(config);
        customBaseUrl = cfgBaseUrl;
        selectedApiKey = apiKey;

        const modelMatch = config.match(/^model\s*=\s*"([^"]+)"/m);
        if (modelMatch) selectedModel = modelMatch[1];

        // Parse subagent settings
        const subagentModelMatch = config.match(/^default_subagent_model\s*=\s*"([^"]+)"/m);
        if (subagentModelMatch) subagentModel = subagentModelMatch[1];
      });
    }
  });

  const currentBaseUrl = $derived(getCurrentCodexProviderSettings(codexStatus?.config).baseUrl);

  const configStatus = $derived.by(() => {
    if (!codexStatus?.installed) return null;
    if (!codexStatus.config) return "not_configured";
    return matchKnownEndpoint(currentBaseUrl, { tunnelPublicUrl, tailscaleUrl }) ? "configured" : "other";
  });

  const getEffectiveBaseUrl = () => {
    const url = (customBaseUrl || `${baseUrl}/v1`).replace(/\/+$/, "");
    // Ensure URL ends with /v1
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const getDisplayUrl = () => customBaseUrl || `${baseUrl}/v1`;

  const checkCodexStatus = async () => {
    checkingCodex = true;
    try {
      const res = await fetch("/api/cli-tools/codex-settings", { cache: "no-store" });
      const data = await res.json();
      codexStatus = data;
    } catch (error) {
      codexStatus = { installed: false, error: error.message };
    } finally {
      checkingCodex = false;
    }
  };

  const handleApplySettings = async () => {
    applying = true;
    message = null;
    try {
      // Use sk_9router for localhost if no key, otherwise use selected key
      const keyToUse = (selectedApiKey && selectedApiKey.trim())
        ? selectedApiKey
        : (!cloudEnabled ? "sk_9router" : selectedApiKey);

      const res = await fetch("/api/cli-tools/codex-settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          model: selectedModel,
          subagentModel: subagentModel || selectedModel
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: "Settings applied successfully!" };
        checkCodexStatus();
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
      const res = await fetch("/api/cli-tools/codex-settings", { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        selectedModel = "";
        subagentModel = "";
        checkCodexStatus();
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
    // Auto-set subagent model if not set
    if (!subagentModel) {
      subagentModel = model.value;
    }
    modalOpen = false;
  };

  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");

    const effectiveSubagentModel = subagentModel || selectedModel;

    const configContent = `# 9Router Configuration for Codex CLI
model = "${selectedModel}"
model_provider = "9router"

[model_providers.9router]
name = "9Router"
base_url = "${getEffectiveBaseUrl()}"
wire_api = "responses"

[model_providers.9router.http_headers]
Authorization = "Bearer ${keyToUse}"

[agents]
default_subagent_model = "${effectiveSubagentModel}"
`;

    return [
      {
        filename: "~/.codex/config.toml",
        content: configContent,
      },
    ];
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src="/providers/codex.png" alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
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
      {#if checkingCodex}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking Codex CLI...</span>
        </div>
      {/if}

      {#if !checkingCodex && codexStatus && !codexStatus.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">Codex CLI not detected locally</p>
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
                  <code class="block px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs">npm install -g @openai/codex</code>
                </div>
                <p class="text-text-muted">After installation, run <code class="px-1 bg-black/5 dark:bg-white/5 rounded">codex</code> to verify.</p>
                <div class="pt-2 border-t border-border">
                  <p class="text-text-muted text-xs">
                    Codex reads custom providers from <code class="px-1 bg-black/5 dark:bg-white/5 rounded">~/.codex/config.toml</code>.
                    Click &quot;Apply&quot; to auto-configure.
                  </p>
                </div>
              </div>
            </div>
          {/if}
        </div>
      {/if}

      {#if !checkingCodex && codexStatus?.installed}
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
          {#if codexStatus?.config && currentBaseUrl}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {currentBaseUrl}
              </span>
            </div>
          {/if}

          <!-- API Key -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <!-- Model -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Model</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="relative w-full min-w-0">
              <input type="text" value={selectedModel} oninput={(e) => (selectedModel = e.currentTarget.value)} placeholder="provider/model-id" class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25" />
              {#if selectedModel}
                <button onclick={() => (selectedModel = "")} class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500" title="Clear"><span class="material-symbols-outlined" style="font-size: 14px">close</span></button>
              {/if}
            </div>
            <button onclick={() => (modalOpen = true)} disabled={!activeProviders?.length} class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${activeProviders?.length ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>Select Model</button>
          </div>

          <!-- Subagent Model -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Subagent Model</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="relative w-full min-w-0">
              <input
                type="text"
                value={subagentModel}
                oninput={(e) => (subagentModel = e.currentTarget.value)}
                placeholder={selectedModel || "provider/model-id (defaults to main model)"}
                class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
              />
              {#if subagentModel}
                <button
                  onclick={() => (subagentModel = "")}
                  class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                  title="Clear (will use main model)"
                >
                  <span class="material-symbols-outlined" style="font-size: 14px">close</span>
                </button>
              {/if}
            </div>
            <button
              onclick={() => (subagentModalOpen = true)}
              disabled={!activeProviders?.length}
              class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${activeProviders?.length ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
            >
              Select Model
            </button>
          </div>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
          <Button variant="primary" size="md" onclick={handleApplySettings} disabled={(!selectedApiKey && (cloudEnabled && apiKeys.length > 0)) || !selectedModel} loading={applying}>
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleResetSettings} disabled={restoring} loading={restoring}>
            <span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset
          </Button>
          <Button variant="ghost" size="md" onclick={() => (showManualConfigModal = true)}>
            <span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config
          </Button>
        </div>

        <!-- Additional Models -->
        <div class="mt-4 pt-4 border-t border-border flex flex-col gap-3">
          <div class="flex items-center justify-between">
            <div class="flex items-center gap-2">
              <span class="text-xs font-semibold text-text-main flex items-center gap-1.5">
                <span class="material-symbols-outlined text-[16px] text-primary">layers</span>
                Additional Models
              </span>
              {#if profiles.length > 0}
                <span class="px-1.5 py-0.2 bg-brand-500/10 text-primary text-[10px] font-medium rounded-full">
                  {profiles.length}
                </span>
              {/if}
            </div>
          </div>

          <!-- Quick Add Model bar -->
          <div class="flex flex-col gap-1.5 p-2.5 bg-surface/40 border border-border rounded-lg">
            <div class="grid grid-cols-1 gap-2 sm:grid-cols-[10rem_1fr_auto_auto] sm:items-center">
              <input
                type="text"
                value={aliasInput}
                oninput={(e) => {
                  const cleaned = e.currentTarget.value.toLowerCase().replace(/[^a-z0-9_-]/g, "");
                  aliasInput = cleaned;
                  e.currentTarget.value = cleaned;
                }}
                placeholder="Alias (e.g. claude)"
                class="h-9 w-full min-w-0 rounded-full px-3 font-mono text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                onkeydown={(e) => e.key === "Enter" && handleAddProfileWithAlias()}
              />
              <div class="relative w-full min-w-0">
                <input
                  type="text"
                  value={modelInput}
                  oninput={(e) => {
                    const val = e.currentTarget.value;
                    modelInput = val;
                    const provider = val.includes("/") ? val.split("/")[0] : val;
                    aliasInput = deriveProfileNameFromModel(provider, profiles.map((p) => p.name));
                  }}
                  placeholder="provider/model-id"
                  class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                  onkeydown={(e) => e.key === "Enter" && handleAddProfileWithAlias()}
                />
                {#if modelInput}
                  <button
                    onclick={() => (modelInput = "")}
                    class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                    title="Clear"
                  >
                    <span class="material-symbols-outlined" style="font-size: 14px">close</span>
                  </button>
                {/if}
              </div>
              <button
                onclick={() => (profileModalOpen = true)}
                disabled={!activeProviders?.length}
                class={`w-full sm:w-auto h-9 rounded-full px-3 text-xs transition-colors whitespace-nowrap sm:shrink-0 ${
                  activeProviders?.length
                    ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer"
                    : "opacity-50 cursor-not-allowed border-border"
                }`}
              >
                Select Model
              </button>
              <Button
                variant="primary"
                size="md"
                onclick={handleAddProfileWithAlias}
                disabled={!aliasInput.trim() || !modelInput.trim() || creatingProfile}
                loading={creatingProfile}
                class="whitespace-nowrap"
              >
                <span class="material-symbols-outlined text-[15px] mr-1">add</span>
                Add
              </Button>
            </div>
          </div>

          {#if profiles.length === 0}
            <div class="flex flex-col items-center justify-center p-4 border border-dashed border-border rounded-lg text-center bg-surface/30">
              <span class="material-symbols-outlined text-[20px] text-text-muted mb-1 opacity-60">
                terminal
              </span>
              <p class="text-xs text-text-muted">
                Only the main model is active. Add an alias above to configure more models for Codex CLI.
              </p>
            </div>
          {:else}
            <div class="grid grid-cols-1 sm:grid-cols-2 gap-2">
              {#each profiles as p (p.name)}
                {@const providerId = p.model.includes("/") ? p.model.split("/")[0] : p.name}
                {@const isCopied = copiedCommand === p.command}
                <div
                  class="flex items-center justify-between gap-2 p-2.5 bg-surface/50 border border-border hover:border-border-hover rounded-lg transition-colors group"
                >
                  <div class="flex items-center gap-2.5 min-w-0">
                    <div class="size-6 flex items-center justify-center shrink-0 rounded bg-black/5 dark:bg-white/5 p-0.5">
                      <ProviderIcon {providerId} size={18} fallbackText={p.name.slice(0, 2).toUpperCase()} />
                    </div>
                    <div class="min-w-0 flex flex-col">
                      <span class="font-medium text-xs text-text-main truncate">
                        {p.name}
                      </span>
                      <span class="text-[11px] text-text-muted truncate font-mono">
                        {p.model}
                      </span>
                    </div>
                  </div>

                  <div class="flex items-center gap-1 shrink-0">
                    <button
                      onclick={() => handleCopyCommand(p.command)}
                      class={`flex items-center gap-1 px-2 py-1 rounded text-[11px] font-mono border transition-all ${
                        isCopied
                          ? "bg-green-500/10 border-green-500/30 text-green-600 dark:text-green-400"
                          : "bg-surface border-border text-text-muted hover:text-text-main hover:border-brand-500/50 cursor-pointer"
                      }`}
                      title="Click to copy command"
                    >
                      <span class="material-symbols-outlined text-[13px]">
                        {isCopied ? "check" : "terminal"}
                      </span>
                      <span class="hidden md:inline">{p.command}</span>
                      <span class="md:hidden">copy</span>
                    </button>

                    <button
                      type="button"
                      aria-label={`Delete profile ${p.name}`}
                      onclick={() => handleDeleteProfile(p.name)}
                      disabled={deletingProfile === p.name}
                      class="p-1 text-text-muted hover:text-red-500 opacity-100 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 transition-opacity rounded"
                      title="Delete model"
                    >
                      <span class="material-symbols-outlined text-[15px]">close</span>
                    </button>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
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
      title="Select Model for Codex"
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
      title="Select Subagent Model for Codex"
    />
  {/if}

  {#if profileModalOpen}
    <ModelSelectModal
      isOpen={profileModalOpen}
      onClose={() => (profileModalOpen = false)}
      onSelect={handleModelSelectForAlias}
      selectedModel={modelInput}
      {activeProviders}
      {modelAliases}
      title="Select Model for Codex CLI"
    />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="Codex CLI - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
