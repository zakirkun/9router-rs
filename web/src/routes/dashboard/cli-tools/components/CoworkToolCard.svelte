<script>
  import { untrack } from "svelte";
  import { Card, Button, Input, Modal, ManualConfigModal, ComboFormModal, McpMarketplaceModal, ModelSelectModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";

  const ENDPOINT = "/api/cli-tools/cowork-settings";

  const stripV1 = (url) => (url || "").replace(/\/v1\/?$/, "");
  const ensureV1 = (url) => {
    const trimmed = (url || "").replace(/\/+$/, "");
    if (!trimmed) return "";
    return /\/v1$/.test(trimmed) ? trimmed : `${trimmed}/v1`;
  };

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl = undefined,
    apiKeys,
    activeProviders,
    hasActiveProviders,
    cloudEnabled,
    cloudUrl = undefined,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
    initialStatus = undefined,
  } = $props();

  let status = $state(untrack(() => initialStatus) || null);
  let checking = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let selectedApiKey = $state("");
  let selectedModels = $state([]);
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let plugins = $state([]);
  let localPlugins = $state([]);
  let customPlugins = $state([]);
  let modelAliases = $state({});
  let comboModalOpen = $state(false);
  let modelSelectOpen = $state(false);
  let marketplaceOpen = $state(false);
  let addMcpOpen = $state(false);
  let addMcpForm = $state({ name: "", url: "" });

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
      });
    }
  });

  $effect(() => {
    if (!isExpanded) return;
    untrack(() => {
      fetch("/api/models/alias")
        .then((r) => (r.ok ? r.json() : null))
        .then((data) => {
          if (data) modelAliases = data.aliases || {};
        })
        .catch(() => {});
    });
  });

  $effect(() => {
    const currentStatus = status;
    untrack(() => {
      if (currentStatus?.cowork?.models?.length) {
        selectedModels = currentStatus.cowork.models;
      }
      if (currentStatus?.cowork?.baseUrl && !customBaseUrl) {
        customBaseUrl = stripV1(currentStatus.cowork.baseUrl);
      }
      // Initialize plugins: from current config, fallback to defaultPlugins
      if (Array.isArray(currentStatus?.cowork?.plugins) && currentStatus.cowork.plugins.length > 0) {
        plugins = currentStatus.cowork.plugins;
      } else if (plugins.length === 0 && Array.isArray(currentStatus?.defaultPlugins)) {
        plugins = currentStatus.defaultPlugins;
      }
      if (Array.isArray(currentStatus?.cowork?.localPlugins)) {
        localPlugins = currentStatus.cowork.localPlugins;
      }
      if (Array.isArray(currentStatus?.cowork?.customPlugins) && currentStatus.cowork.customPlugins.length > 0) {
        customPlugins = currentStatus.cowork.customPlugins;
      }
    });
  });

  const checkStatus = async () => {
    checking = true;
    try {
      const res = await fetch(ENDPOINT);
      const data = await res.json();
      status = data;
    } catch (error) {
      status = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  const getEffectiveBaseUrl = () => ensureV1(customBaseUrl);

  const currentBaseUrl = $derived(status?.cowork?.baseUrl || "");

  const configStatus = $derived.by(() => {
    if (!status?.installed) return null;
    const url = status?.cowork?.baseUrl;
    if (!url) return "not_configured";
    return status.has9Router ? "configured" : "other";
  });

  const handleApply = async () => {
    message = null;
    const effectiveUrl = getEffectiveBaseUrl();

    if (selectedModels.length === 0) {
      message = { type: "error", text: "Please select at least one model" };
      return;
    }

    applying = true;
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);

      const res = await fetch(ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: effectiveUrl,
          apiKey: keyToUse,
          models: selectedModels,
          plugins,
          localPlugins,
          customPlugins,
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: "Settings applied. Quit & reopen Claude Desktop to load." };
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

  const handleCreateCombo = async ({ name, models }) => {
    try {
      const res = await fetch("/api/combos", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name, models }),
      });
      if (!res.ok) {
        const err = await res.json();
        message = { type: "error", text: err.error || "Failed to create combo" };
        return;
      }
      if (!selectedModels.includes(name)) {
        selectedModels = [...selectedModels, name];
      }
      comboModalOpen = false;
      message = { type: "success", text: `Combo "${name}" created and added.` };
    } catch (error) {
      message = { type: "error", text: error.message };
    }
  };

  const handleAddModel = (model) => {
    const value = model?.value || model?.name || model;
    if (!value || selectedModels.includes(value)) return;
    selectedModels = [...selectedModels, value];
  };

  const handleRemoveModel = (model) => {
    const value = model?.value || model?.name || model;
    selectedModels = selectedModels.filter((item) => item !== value);
  };

  const handleReset = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch(ENDPOINT, { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully" };
        selectedModels = [];
        plugins = status?.defaultPlugins || [];
        localPlugins = [];
        customPlugins = [];
        checkStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to reset" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      restoring = false;
    }
  };

  const addPlugin = (p) => {
    if (plugins.some((x) => x.name === p.name)) return;
    plugins = [...plugins, p];
  };

  const removePlugin = (name) => {
    plugins = plugins.filter((p) => p.name !== name);
  };

  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");

    const modelsToShow = selectedModels.length > 0 ? selectedModels : ["provider/model-id"];
    const cfg = {
      inferenceProvider: "gateway",
      inferenceGatewayBaseUrl: getEffectiveBaseUrl() || "https://your-public-host/v1",
      inferenceGatewayApiKey: keyToUse,
      inferenceModels: modelsToShow.map((name) => ({ name })),
    };

    return [{
      filename: "~/Library/Application Support/Claude-3p/configLibrary/<appliedId>.json",
      content: JSON.stringify(cfg, null, 2),
    }];
  };

  const nonExaPlugins = $derived(plugins.filter((p) => p.name !== "exa"));
  const exaEnabled = $derived(plugins.some((p) => p.name === "exa"));
  const exaDef = $derived((status?.defaultPlugins || []).find((d) => d.name === "exa"));
  const browserDef = $derived((status?.localStdioPlugins || []).find((p) => p.name === "browsermcp"));
  const browserEnabled = $derived(localPlugins.includes("browsermcp"));
  const otherLocalPlugins = $derived(
    Array.isArray(status?.localStdioPlugins)
      ? status.localStdioPlugins.filter((p) => p.name !== "browsermcp")
      : []
  );
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src={tool.image} alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
      </div>
      <div class="min-w-0">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if configStatus === "configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-green-500/10 text-green-700 dark:text-green-400 rounded-full">Connected</span>
          {/if}
          {#if configStatus === "not_configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-yellow-500/10 text-yellow-700 dark:text-yellow-400 rounded-full">Not configured</span>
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
          <span>Checking Claude Cowork...</span>
        </div>
      {/if}

      {#if !checking && status && !status.installed}
        <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
          <div class="flex items-start gap-3">
            <span class="material-symbols-outlined text-yellow-500">warning</span>
            <div class="flex-1">
              <p class="font-medium text-yellow-700 dark:text-yellow-400">Claude Desktop (Cowork mode) not detected</p>
              <p class="text-sm text-text-muted">Open Claude Desktop → Help → Troubleshooting → Enable Developer mode → Configure third-party inference, then return here.</p>
            </div>
          </div>
          <div class="pl-9">
            <Button variant="secondary" size="sm" onclick={() => (showManualConfigModal = true)} class="!bg-yellow-500/20 !border-yellow-500/40 !text-yellow-700 dark:!text-yellow-300 hover:!bg-yellow-500/30">
              <span class="material-symbols-outlined text-[18px] mr-1">content_copy</span>
              Manual Config
            </Button>
          </div>
        </div>
      {/if}

      {#if !checking && status?.installed}
        <div class="flex flex-col gap-2">
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <BaseUrlSelect
              value={getEffectiveBaseUrl()}
              onChange={(url) => (customBaseUrl = stripV1(url))}
              {tunnelEnabled}
              {tunnelPublicUrl}
              {tailscaleEnabled}
              {tailscaleUrl}
              {cloudEnabled}
              {cloudUrl}
              currentUrl={currentBaseUrl}
            />
          </div>

          {#if status?.cowork?.baseUrl}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {status.cowork.baseUrl}
              </span>
            </div>
          {/if}

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Models</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="flex-1 flex items-center gap-2">
              <div class="flex-1 flex flex-wrap items-center gap-1.5 min-h-9 px-3 py-1.5 lg-inset rounded-[18px]">
                {#if selectedModels.length === 0}
                  <span class="text-xs text-text-muted">No models selected</span>
                {:else}
                  {#each selectedModels as m (m)}
                    <span class="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-xs bg-black/5 dark:bg-white/5 text-text-muted border border-transparent hover:border-border">
                      {m}
                      <button onclick={() => handleRemoveModel(m)} class="ml-0.5 hover:text-red-500">
                        <span class="material-symbols-outlined text-[12px]">close</span>
                      </button>
                    </span>
                  {/each}
                {/if}
              </div>
              <button onclick={() => (comboModalOpen = true)} disabled={!hasActiveProviders} class={`shrink-0 px-2 py-1.5 rounded border text-xs whitespace-nowrap transition-colors ${hasActiveProviders ? "bg-primary/10 border-primary/40 text-primary hover:bg-primary/20 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>+ Combo</button>
            </div>
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-start sm:gap-2">
            <span class="w-32 shrink-0 text-sm font-semibold text-text-main text-right pt-2">MCP</span>
            <span class="material-symbols-outlined text-text-muted text-[14px] mt-2">arrow_forward</span>
            <div class="flex-1 flex flex-col gap-1">
              <!-- Preset plugins -->
              {#each nonExaPlugins as p (p.name)}
                <div class="flex items-center gap-2 px-2 py-1 bg-surface rounded border border-border">
                  <span class="text-xs font-medium min-w-0 truncate flex-shrink-0">{p.title || p.name}</span>
                  {#if p.oauth}
                    <span class="text-[8px] text-amber-700 shrink-0">OAuth</span>
                  {/if}
                  <div class="flex-1 flex flex-wrap gap-1 overflow-hidden" style="max-height: 1.5rem">
                    {#if Array.isArray(p.toolNames)}
                      {#each p.toolNames.slice(0, 6) as t (t)}
                        <span class="text-[9px] px-1 py-0.5 rounded bg-black/5 dark:bg-white/5 text-text-muted whitespace-nowrap">{t}</span>
                      {/each}
                    {/if}
                    {#if Array.isArray(p.toolNames) && p.toolNames.length > 6}
                      <span class="text-[9px] px-1 py-0.5 rounded bg-black/5 dark:bg-white/5 text-text-muted whitespace-nowrap">+{p.toolNames.length - 6}</span>
                    {/if}
                  </div>
                  <button onclick={() => removePlugin(p.name)} class="shrink-0 hover:text-red-500 ml-auto">
                    <span class="material-symbols-outlined text-[12px]">close</span>
                  </button>
                </div>
              {/each}
              <!-- Custom plugins -->
              {#each customPlugins as p (p.name)}
                <div class="flex items-center gap-2 px-2 py-1 bg-surface rounded border border-border">
                  <span class="text-xs font-medium min-w-0 truncate flex-shrink-0">{p.name}</span>
                  <span class="text-[8px] px-1 py-0.5 rounded bg-blue-500/10 text-blue-500 shrink-0">custom</span>
                  <span class="flex-1 text-[9px] text-text-muted truncate">{p.url}</span>
                  <button onclick={() => (customPlugins = customPlugins.filter((x) => x.name !== p.name))} class="shrink-0 hover:text-red-500 ml-auto">
                    <span class="material-symbols-outlined text-[12px]">close</span>
                  </button>
                </div>
              {/each}
              {#if nonExaPlugins.length === 0 && customPlugins.length === 0}
                <div class="h-9 rounded-full px-3 text-xs text-text-muted lg-inset">No MCPs added</div>
              {/if}
              <!-- Actions row -->
              <div class="flex items-center gap-2 mt-0.5">
                <button onclick={() => (marketplaceOpen = true)} class="h-9 rounded-full px-3 border text-xs bg-primary/10 border-primary/40 text-primary hover:bg-primary/20 cursor-pointer whitespace-nowrap">
                  + Browse
                </button>
                <button onclick={() => { addMcpForm = { name: "", url: "" }; addMcpOpen = true; }} class="h-9 rounded-full px-3 border text-xs lg-inset text-text-muted hover:border-primary hover:text-primary cursor-pointer whitespace-nowrap">
                  + Custom
                </button>
                <a href="https://mcp.so" target="_blank" rel="noopener noreferrer" class="text-[10px] text-text-muted hover:text-primary underline ml-auto">Find MCPs →</a>
              </div>
            </div>
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-start sm:gap-2">
            <span class="w-32 shrink-0 text-sm font-semibold text-text-main text-right pt-1">Tools</span>
            <span class="material-symbols-outlined text-text-muted text-[14px] mt-1.5">arrow_forward</span>
            <div class="flex-1 flex flex-col gap-1.5">
              <label class="flex items-start gap-2 cursor-pointer px-2 py-1.5 bg-surface rounded border border-border">
                <input
                  type="checkbox"
                  checked={exaEnabled}
                  onchange={(e) => {
                    if (e.currentTarget.checked && exaDef) plugins = [...plugins.filter((p) => p.name !== "exa"), exaDef];
                    else plugins = plugins.filter((p) => p.name !== "exa");
                  }}
                  class="mt-0.5"
                />
                <div class="flex-1 min-w-0">
                  <div class="text-xs font-medium">Web Search & Fetch (Exa)</div>
                  <p class="text-[10px] text-text-muted leading-snug">Replaces built-in WebSearch/WebFetch. Auto-strips duplicates from tool list.</p>
                </div>
              </label>
              {#if browserDef}
                <label class="flex items-start gap-2 cursor-pointer px-2 py-1.5 bg-surface rounded border border-border">
                  <input
                    type="checkbox"
                    checked={browserEnabled}
                    onchange={(e) => (localPlugins = e.currentTarget.checked ? [...localPlugins, "browsermcp"] : localPlugins.filter((n) => n !== "browsermcp"))}
                    class="mt-0.5"
                  />
                  <div class="flex-1 min-w-0">
                    <div class="text-xs font-medium">Browser Control (Browser MCP)</div>
                    <p class="text-[10px] text-text-muted leading-snug">
                      Controls your running Chrome. Auto-strips Cowork&apos;s built-in browser tools.{" "}
                      <a href={browserDef.extensionUrl} target="_blank" rel="noopener noreferrer" class="text-primary underline">Install Chrome extension</a>
                    </p>
                  </div>
                </label>
              {/if}
            </div>
          </div>

          {#if otherLocalPlugins.length > 0}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-start sm:gap-2">
              <span class="w-32 shrink-0 text-sm font-semibold text-text-main text-right pt-1">Local Plugins</span>
              <span class="material-symbols-outlined text-text-muted text-[14px] mt-1.5">arrow_forward</span>
              <div class="flex-1 flex flex-col gap-2">
                <div class="flex flex-col gap-1.5 px-2 py-1.5 bg-surface rounded border border-border">
                  {#each otherLocalPlugins as p (p.name)}
                    {@const enabled = localPlugins.includes(p.name)}
                    <label class="flex items-start gap-2 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={enabled}
                        onchange={(e) => (localPlugins = e.currentTarget.checked ? [...localPlugins, p.name] : localPlugins.filter((n) => n !== p.name))}
                        class="mt-0.5"
                      />
                      <div class="flex-1 min-w-0">
                        <div class="flex flex-wrap items-center gap-1.5">
                          <span class="text-xs font-medium">{p.title}</span>
                          <span class="text-[8px] text-amber-700">stdio</span>
                        </div>
                        <p class="text-[10px] text-text-muted leading-snug">{p.description}</p>
                        {#if p.extensionUrl}
                          <a href={p.extensionUrl} target="_blank" rel="noopener noreferrer" class="text-[10px] text-primary underline">Install Chrome extension</a>
                        {/if}
                      </div>
                    </label>
                  {/each}
                </div>
                <p class="text-[10px] text-text-muted leading-snug">
                  ⚠️ Local plugins run as subprocess via <code class="px-1 py-0.5 rounded bg-black/5 dark:bg-white/5">npx</code>. Requires Node.js installed.
                </p>
              </div>
            </div>
          {/if}
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-700" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="flex flex-col sm:flex-row sm:items-center gap-2">
          <Button variant="primary" size="md" onclick={handleApply} disabled={selectedModels.length === 0} loading={applying} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          <Button variant="secondary" size="md" onclick={handleReset} disabled={!status.has9Router} loading={restoring} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset
          </Button>
          <Button variant="ghost" size="md" onclick={() => (showManualConfigModal = true)} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config
          </Button>
        </div>
      {/if}
    </div>
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="Claude Cowork - Manual Configuration"
    configs={getManualConfigs()}
  />

  {#if comboModalOpen}
    <ComboFormModal
      isOpen={comboModalOpen}
      combo={null}
      onClose={() => (comboModalOpen = false)}
      onSave={handleCreateCombo}
      {activeProviders}
      forcePrefix="claude-"
      title="Create Cowork Combo"
    />
  {/if}

  {#if modelSelectOpen}
    <ModelSelectModal
      isOpen={modelSelectOpen}
      onClose={() => (modelSelectOpen = false)}
      onSelect={handleAddModel}
      onDeselect={handleRemoveModel}
      {activeProviders}
      {modelAliases}
      title="Select Cowork Model"
      addedModelValues={selectedModels}
      closeOnSelect={false}
    />
  {/if}

  <McpMarketplaceModal
    isOpen={marketplaceOpen}
    onClose={() => (marketplaceOpen = false)}
    onAdd={addPlugin}
    addedNames={plugins.map((p) => p.name)}
  />

  <Modal
    isOpen={addMcpOpen}
    onClose={() => (addMcpOpen = false)}
    title="Add Custom MCP"
    size="sm"
  >
    {#snippet footer()}
      <Button variant="ghost" onclick={() => (addMcpOpen = false)}>Cancel</Button>
      <Button
        variant="primary"
        disabled={!addMcpForm.name.trim() || !addMcpForm.url.trim()}
        onclick={() => {
          const name = addMcpForm.name.trim();
          if (!name || !addMcpForm.url.trim()) return;
          customPlugins = [...customPlugins.filter((x) => x.name !== name), { name, url: addMcpForm.url.trim(), transport: "sse", custom: true }];
          addMcpOpen = false;
        }}
      >
        Add
      </Button>
    {/snippet}
    <div class="flex flex-col gap-4">
      <Input
        label="Name"
        placeholder="my-mcp"
        value={addMcpForm.name}
        onChange={(e) => (addMcpForm = { ...addMcpForm, name: e.target.value.replace(/\s+/g, "-").toLowerCase() })}
      />
      <Input
        label="SSE URL"
        placeholder="https://your-mcp-server.com/sse"
        value={addMcpForm.url}
        onChange={(e) => (addMcpForm = { ...addMcpForm, url: e.target.value })}
      />
    </div>
  </Modal>
</Card>
