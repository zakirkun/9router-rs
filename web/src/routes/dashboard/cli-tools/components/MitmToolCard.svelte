<script>
  import { untrack } from "svelte";
  import { Card, Button, Badge, Input, ModelSelectModal, Modal } from "$lib/shared/components";
  import { TOOL_HOSTS } from "$lib/shared/constants/mitmToolHosts";

  /**
   * Per-tool MITM card — shows DNS status + model mappings.
   * - Auto-saves model mapping on blur or modal select
   * - Skips sudo modal if password is already cached
   * - Model mappings can only be edited when DNS is active
   */
  let {
    tool,
    isExpanded,
    onToggle,
    serverRunning,
    dnsActive,
    hasCachedPassword,
    needsSudoPassword,
    isWin,
    apiKeys,
    activeProviders,
    hasActiveProviders,
    modelAliases = {},
    cloudEnabled,
    onDnsChange,
  } = $props();

  let loading = $state(false);
  let warning = $state(null);
  let showPasswordModal = $state(false);
  let sudoPassword = $state("");
  let pendingDnsAction = $state(null);
  let modalError = $state(null);
  let modelMappings = $state({});
  let modalOpen = $state(false);
  let currentEditingAlias = $state(null);

  const mitmHosts = $derived(TOOL_HOSTS[tool.id] ?? []);
  const canRunWithoutPassword = $derived(isWin || hasCachedPassword || needsSudoPassword === false);

  const loadSavedMappings = async () => {
    try {
      const res = await fetch(`/api/cli-tools/antigravity-mitm/alias?tool=${tool.id}`);
      if (res.ok) {
        const data = await res.json();
        if (Object.keys(data.aliases || {}).length > 0) modelMappings = data.aliases;
      }
    } catch { /* ignore */ }
  };

  $effect(() => {
    if (isExpanded) {
      untrack(() => loadSavedMappings());
    }
  });

  const saveMappings = async (mappings) => {
    try {
      await fetch("/api/cli-tools/antigravity-mitm/alias", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ tool: tool.id, mappings }),
      });
    } catch { /* ignore */ }
  };

  const handleMappingBlur = (alias, value) => {
    saveMappings({ ...modelMappings, [alias]: value });
  };

  const handleModelMappingChange = (alias, value) => {
    modelMappings = { ...modelMappings, [alias]: value };
  };

  const openModelSelector = (alias) => {
    currentEditingAlias = alias;
    modalOpen = true;
  };

  const handleModelSelect = (model) => {
    if (!currentEditingAlias || model.isPlaceholder) return;
    const updated = { ...modelMappings, [currentEditingAlias]: model.value };
    modelMappings = updated;
    saveMappings(updated);
  };

  const handleDnsToggle = () => {
    if (!serverRunning) return;
    const action = dnsActive ? "disable" : "enable";
    if (canRunWithoutPassword) {
      doDnsAction(action, "");
    } else {
      pendingDnsAction = action;
      showPasswordModal = true;
      modalError = null;
    }
  };

  const doDnsAction = async (action, password) => {
    loading = true;
    warning = null;
    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ tool: tool.id, action, sudoPassword: password }),
      });
      const data = await res.json();
      if (!res.ok) throw new Error(data.error || "Failed to toggle DNS");

      if (action === "enable") {
        warning = `Restart ${tool.name} to apply changes`;
      }

      showPasswordModal = false;
      sudoPassword = "";
      onDnsChange?.(data);
    } catch { /* ignore */ } finally {
      loading = false;
      pendingDnsAction = null;
    }
  };

  const handleConfirmPassword = () => {
    if (!sudoPassword.trim()) {
      modalError = "Sudo password is required";
      return;
    }
    doDnsAction(pendingDnsAction, sudoPassword);
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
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
      </div>
      <div class="min-w-0">
        <div class="flex flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if !serverRunning}
            <Badge variant="default" size="sm">Server off</Badge>
          {:else if dnsActive}
            <Badge variant="success" size="sm">Active</Badge>
          {:else}
            <Badge variant="warning" size="sm">DNS off</Badge>
          {/if}
        </div>
        <p class="text-xs text-text-muted sm:truncate">Intercept {tool.name} requests via MITM proxy</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>
      expand_more
    </span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      <!-- Hosts -->
      {#if mitmHosts.length > 0}
        <div class="mt-2 rounded-md border border-border bg-surface/50 px-2 py-1.5">
          <p class="text-[10px] font-medium tracking-wide text-text-main/80 mb-1">
            Edit hosts file manually to add the following entries:
          </p>
          <ul class="list-none space-y-0.5 font-mono text-[10px] text-text-muted break-all">
            {#each mitmHosts as h (h)}
              <li>127.0.0.1 {h}</li>
            {/each}
          </ul>
        </div>
      {/if}
      <!-- Info -->
      <div class="flex flex-col gap-0.5 text-[11px] text-text-muted px-1">
        <p>Toggle DNS to redirect {tool.name} traffic through 9Router via MITM.</p>
        {#if !dnsActive}
          <p class="text-amber-700 text-[10px] mt-1">
            ⚠️ Enable DNS to edit model mappings
          </p>
        {/if}
      </div>

      <!-- Model Mappings -->
      {#if tool.defaultModels?.length > 0}
        <div class="flex flex-col gap-2">
          {#each tool.defaultModels as model (model.alias)}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[9rem_auto_1fr_auto] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">{model.name}</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
              <div class="relative w-full min-w-0">
                <input
                  type="text"
                  value={modelMappings[model.alias] || ""}
                  oninput={(e) => handleModelMappingChange(model.alias, e.currentTarget.value)}
                  onblur={(e) => handleMappingBlur(model.alias, e.currentTarget.value)}
                  placeholder="provider/model-id"
                  disabled={!dnsActive}
                  class={`h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25 ${!dnsActive ? "opacity-50 cursor-not-allowed" : ""}`}
                />
                {#if modelMappings[model.alias]}
                  <button
                    onclick={() => {
                      handleModelMappingChange(model.alias, "");
                      saveMappings({ ...modelMappings, [model.alias]: "" });
                    }}
                    class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                    title="Clear"
                  >
                    <span class="material-symbols-outlined" style="font-size: 14px;">close</span>
                  </button>
                {/if}
              </div>
              <button
                onclick={() => openModelSelector(model.alias)}
                disabled={!hasActiveProviders || !dnsActive}
                class={`h-9 rounded-full px-3 text-xs transition-colors ${hasActiveProviders && dnsActive ? "lg-inset hover:border-primary cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
              >
                Select
              </button>
            </div>
          {/each}
        </div>
      {/if}

      {#if tool.defaultModels?.length === 0}
        <p class="text-xs text-text-muted px-1">Model mappings will be available soon.</p>
      {/if}

      <!-- Start / Stop DNS button -->
      <div class="flex flex-col gap-2 sm:items-start">
        {#if dnsActive}
          <button
            onclick={handleDnsToggle}
            disabled={!serverRunning || loading}
            class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-red-500/30 bg-red-500/10 px-4 py-2 text-xs font-medium text-red-500 transition-colors hover:bg-red-500/20 disabled:cursor-not-allowed disabled:opacity-50 sm:w-auto sm:py-1.5"
          >
            <span class="material-symbols-outlined text-[16px]">stop_circle</span>
            Stop DNS
          </button>
        {:else}
          <button
            onclick={handleDnsToggle}
            disabled={!serverRunning || loading}
            class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-primary/30 bg-primary/10 px-4 py-2 text-xs font-medium text-primary transition-colors hover:bg-primary/20 disabled:cursor-not-allowed disabled:opacity-50 sm:w-auto sm:py-1.5"
          >
            <span class="material-symbols-outlined text-[16px]">play_circle</span>
            Start DNS
          </button>
        {/if}

        <!-- Warning below button -->
        {#if warning}
          <div class="flex items-center gap-2 px-2 py-1.5 rounded text-xs text-amber-500">
            <span class="material-symbols-outlined text-[14px]">warning</span>
            <span>{warning}</span>
          </div>
        {/if}
      </div>
    </div>
  {/if}
</Card>

<Modal
  isOpen={showPasswordModal}
  onClose={() => { showPasswordModal = false; sudoPassword = ""; modalError = null; }}
  title="Sudo Password Required"
  size="sm"
>
  <div class="flex flex-col gap-4">
    <div class="flex items-start gap-3 p-3 bg-amber-500/10 border border-amber-500/30 rounded-[12px]">
      <span aria-hidden="true" class="material-symbols-outlined text-amber-700 dark:text-amber-400 text-[20px]">warning</span>
      <p class="text-xs text-text-muted">Required to modify /etc/hosts and flush DNS cache</p>
    </div>
    <Input
      label="Sudo password"
      type="password"
      autocomplete="current-password"
      placeholder="Enter sudo password"
      value={sudoPassword}
      onChange={(e) => (sudoPassword = e.target.value)}
      onkeydown={(e) => { if (e.key === "Enter" && !loading) handleConfirmPassword(); }}
    />
    {#if modalError}
      <div role="alert" class="flex items-center gap-2 px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-700 dark:text-red-400">
        <span aria-hidden="true" class="material-symbols-outlined text-[14px]">error</span>
        <span>{modalError}</span>
      </div>
    {/if}
  </div>
  {#snippet footer()}
    <Button variant="ghost" size="sm" onclick={() => { showPasswordModal = false; sudoPassword = ""; modalError = null; }} disabled={loading}>
      Cancel
    </Button>
    <Button variant="primary" size="sm" onclick={handleConfirmPassword} {loading}>
      Confirm
    </Button>
  {/snippet}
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
