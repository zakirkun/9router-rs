<script>
  import { untrack } from "svelte";
  import { Card, Button, Badge, Modal, Input, ModelSelectModal } from "$lib/shared/components";

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl = undefined,
    apiKeys,
    activeProviders,
    hasActiveProviders,
    cloudEnabled,
    initialStatus = undefined,
  } = $props();

  let status = $state(untrack(() => initialStatus) || null);
  let loading = $state(false);
  let startingStep = $state(null); // "cert" | "server" | "dns" | null
  let showPasswordModal = $state(false);
  let sudoPassword = $state("");
  let selectedApiKey = $state("");
  let message = $state(null);
  let modelMappings = $state({});
  let modalOpen = $state(false);
  let currentEditingAlias = $state(null);
  let modelAliases = $state({});

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) status = initialStatus;
  });

  $effect(() => {
    if (!isExpanded) return;
    untrack(() => {
      if (!status) fetchStatus();
      loadSavedMappings();
      fetchModelAliases();
    });
  });

  const loadSavedMappings = async () => {
    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm/alias?tool=antigravity");
      if (res.ok) {
        const data = await res.json();
        const aliases = data.aliases || {};

        if (Object.keys(aliases).length > 0) {
          modelMappings = aliases;
        }
      }
    } catch (error) {
      console.log("Error loading saved mappings:", error);
    }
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

  const fetchStatus = async () => {
    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm");
      if (res.ok) {
        const data = await res.json();
        status = data;
      }
    } catch (error) {
      console.log("Error fetching status:", error);
      status = { running: false };
    }
  };

  // MITM elevation is decided by the server OS, not by this browser's OS.
  const serverIsWindows = $derived(status?.isWin === true);
  const canRunWithoutPassword = $derived(
    serverIsWindows || status?.hasCachedPassword || status?.needsSudoPassword === false
  );

  const handleStart = () => {
    if (canRunWithoutPassword) {
      doStart("");
    } else {
      showPasswordModal = true;
      message = null;
    }
  };

  const handleStop = () => {
    if (canRunWithoutPassword) {
      doStop("");
    } else {
      showPasswordModal = true;
      message = null;
    }
  };

  const doStart = async (password) => {
    loading = true;
    message = null;
    // Show steps progressing in order
    startingStep = "cert";
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);

      const res = await fetch("/api/cli-tools/antigravity-mitm", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ apiKey: keyToUse, sudoPassword: password }),
      });

      const data = await res.json();
      if (res.ok) {
        startingStep = null;
        message = { type: "success", text: "MITM started" };
        showPasswordModal = false;
        sudoPassword = "";
        fetchStatus();
      } else {
        startingStep = null;
        message = { type: "error", text: data.error || "Failed to start" };
      }
    } catch (error) {
      startingStep = null;
      message = { type: "error", text: error.message };
    } finally {
      loading = false;
    }
  };

  const doStop = async (password) => {
    loading = true;
    message = null;
    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm", {
        method: "DELETE",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sudoPassword: password }),
      });

      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "MITM stopped" };
        showPasswordModal = false;
        sudoPassword = "";
        fetchStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to stop" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      loading = false;
    }
  };

  const handleConfirmPassword = () => {
    if (!sudoPassword.trim()) {
      message = { type: "error", text: "Sudo password is required" };
      return;
    }
    if (status?.running) {
      doStop(sudoPassword);
    } else {
      doStart(sudoPassword);
    }
  };

  const openModelSelector = (alias) => {
    currentEditingAlias = alias;
    modalOpen = true;
  };

  const handleModelSelect = (model) => {
    if (currentEditingAlias) {
      modelMappings = {
        ...modelMappings,
        [currentEditingAlias]: model.value,
      };
    }
  };

  const handleModelMappingChange = (alias, value) => {
    modelMappings = {
      ...modelMappings,
      [alias]: value,
    };
  };

  const handleSaveMappings = async () => {
    loading = true;
    message = null;

    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm/alias", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ tool: "antigravity", mappings: modelMappings }),
      });

      if (!res.ok) {
        const data = await res.json();
        throw new Error(data.error || "Failed to save mappings");
      }

      message = { type: "success", text: "Mappings saved!" };
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      loading = false;
    }
  };

  const isRunning = $derived(status?.running);
  const statusSteps = $derived([
    { key: "cert", label: "Cert", ok: status?.certExists },
    { key: "server", label: "Server", ok: status?.running },
    { key: "dns", label: "DNS", ok: status?.dnsConfigured },
  ]);
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img
          src="/providers/antigravity.png"
          alt={tool.name}
          width={32}
          height={32}
          class="size-8 object-contain rounded-lg"
          sizes="32px"
          onerror={(e) => { e.currentTarget.style.display = "none"; }}
          loading="lazy"
          decoding="async"
        />
      </div>
      <div class="min-w-0">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if isRunning}
            <Badge variant="success" size="sm">Active</Badge>
          {:else}
            <Badge variant="default" size="sm">Inactive</Badge>
          {/if}
        </div>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>expand_more</span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      <!-- Status indicators — ordered: Cert → Server → DNS -->
      <div class="flex items-center gap-1">
        {#each statusSteps as { key, label, ok }, i (key)}
          {@const isLoading = startingStep === key}
          <div class="flex items-center">
            <div class="flex items-center gap-1 px-2 py-1 rounded-md">
              {#if isLoading}
                <span class="material-symbols-outlined text-[14px] text-primary animate-spin">progress_activity</span>
              {:else}
                <span class={`material-symbols-outlined text-[14px] ${ok ? "text-green-500" : "text-text-muted"}`}>
                  {ok ? "check_circle" : "radio_button_unchecked"}
                </span>
              {/if}
              <span class={`text-xs font-medium ${isLoading ? "text-primary" : ok ? "text-green-500" : "text-text-muted"}`}>
                {label}
              </span>
            </div>
            {#if i < 2}
              <span class="material-symbols-outlined text-[12px] text-text-muted">arrow_forward</span>
            {/if}
          </div>
        {/each}
      </div>

      <!-- Start/Stop Button -->
      <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
        {#if isRunning}
          <button
            onclick={handleStop}
            disabled={loading}
            class="px-4 py-2 rounded-lg bg-red-500/10 border border-red-500/30 text-red-500 font-medium text-sm flex items-center gap-2 hover:bg-red-500/20 transition-colors disabled:opacity-50"
          >
            <span class="material-symbols-outlined text-[18px]">stop_circle</span>
            Stop MITM
          </button>
        {:else}
          <button
            onclick={handleStart}
            disabled={loading || !hasActiveProviders}
            class="px-4 py-2 rounded-lg bg-brand-500/10 border border-brand-500/30 text-primary font-medium text-sm flex items-center gap-2 hover:bg-brand-500/20 transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            <span class="material-symbols-outlined text-[18px]">play_circle</span>
            Start MITM
          </button>
        {/if}
      </div>

      {#if message?.type === "error"}
        <div class="flex items-center gap-2 px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-600">
          <span class="material-symbols-outlined text-[14px]">error</span>
          <span>{message.text}</span>
        </div>
      {/if}

      <!-- When running: API Key + Model Mappings -->
      {#if isRunning}
        <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
          <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
          <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
          {#if apiKeys.length > 0}
            <select
              value={selectedApiKey}
              onchange={(e) => (selectedApiKey = e.currentTarget.value)}
              class="h-9 w-full min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
            >
              {#each apiKeys as key (key.id)}
                <option value={key.key}>{key.key}</option>
              {/each}
            </select>
          {:else}
            <span class="min-w-0 rounded bg-surface/40 px-2 py-2 text-xs text-text-muted sm:py-1.5">
              {cloudEnabled ? "No API keys - Create one in Keys page" : "sk_9router (default)"}
            </span>
          {/if}
        </div>

        {#each tool.defaultModels as model (model.alias)}
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">{model.name}</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="relative w-full min-w-0">
              <input
                type="text"
                value={modelMappings[model.alias] || ""}
                oninput={(e) => handleModelMappingChange(model.alias, e.currentTarget.value)}
                placeholder="provider/model-id"
                class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
              />
              {#if modelMappings[model.alias]}
                <button
                  onclick={() => handleModelMappingChange(model.alias, "")}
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
              class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${hasActiveProviders ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
            >
              Select
            </button>
          </div>
        {/each}

        <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
          <Button
            variant="primary"
            size="sm"
            onclick={handleSaveMappings}
            disabled={loading || Object.keys(modelMappings).length === 0}
          >
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>
            Save Mappings
          </Button>
        </div>
      {/if}

      <!-- Windows admin warning -->
      {#if !isRunning && serverIsWindows}
        <div class="flex items-center gap-2 px-2 py-1.5 rounded text-xs bg-yellow-500/10 text-yellow-600 border border-yellow-500/20">
          <span class="material-symbols-outlined text-[14px]">warning</span>
          <span>Windows: Run terminal (9Router) as Administrator to enable MITM</span>
        </div>
      {/if}

      <!-- When stopped: how it works -->
      {#if !isRunning}
        <div class="flex flex-col gap-1.5 px-1">
          <p class="text-xs text-text-muted">
            <span class="font-medium text-text-main">How it works:</span> Intercepts Antigravity traffic via DNS redirect, letting you reroute models through 9Router.
          </p>
          <div class="flex flex-col gap-0.5 text-[11px] text-text-muted">
            <span>1. Generates SSL cert & adds to system keychain</span>
            <span>2. Redirects <code class="text-[10px] bg-surface px-1 rounded">daily-cloudcode-pa.googleapis.com</code> → localhost</span>
            <span>3. Maps Antigravity models to any provider via 9Router</span>
          </div>
        </div>
      {/if}
    </div>
  {/if}

  <!-- Password Modal -->
  <Modal
    isOpen={showPasswordModal}
    onClose={() => {
      showPasswordModal = false;
      sudoPassword = "";
      message = null;
    }}
    title="Sudo Password Required"
    size="sm"
  >
    <div class="flex flex-col gap-4">
      <div class="flex items-start gap-3 p-3 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
        <span class="material-symbols-outlined text-yellow-500 text-[20px]">warning</span>
        <p class="text-xs text-text-muted">Required for SSL certificate and DNS configuration</p>
      </div>

      <Input
        type="password"
        placeholder="Enter sudo password"
        value={sudoPassword}
        onChange={(e) => (sudoPassword = e.target.value)}
        onkeydown={(e) => {
          if (e.key === "Enter" && !loading) handleConfirmPassword();
        }}
      />

      {#if message}
        <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
          <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
          <span>{message.text}</span>
        </div>
      {/if}

      <div class="flex items-center justify-end gap-2">
        <Button
          variant="ghost"
          size="sm"
          onclick={() => { showPasswordModal = false; sudoPassword = ""; message = null; }}
          disabled={loading}
        >
          Cancel
        </Button>
        <Button
          variant="primary"
          size="sm"
          onclick={handleConfirmPassword}
          {loading}
        >
          Confirm
        </Button>
      </div>
    </div>
  </Modal>

  <!-- Model Select Modal -->
  {#if modalOpen}
    <ModelSelectModal
      isOpen={modalOpen}
      onClose={() => (modalOpen = false)}
      onSelect={handleModelSelect}
      selectedModel={currentEditingAlias ? modelMappings[currentEditingAlias] : null}
      {activeProviders}
      {modelAliases}
      title={`Select model for ${currentEditingAlias}`}
    />
  {/if}
</Card>
