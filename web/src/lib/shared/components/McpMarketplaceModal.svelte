<script>
  import Modal from "./Modal.svelte";

  const REGISTRY_ENDPOINT = "/api/cli-tools/cowork-mcp-registry";
  const TOOLS_ENDPOINT = "/api/cli-tools/cowork-mcp-tools";

  let { isOpen = false, onClose, onAdd, addedNames = [] } = $props();

  let servers = $state([]);
  let loading = $state(false);
  let search = $state("");
  let filter = $state("all");
  let error = $state(null);
  let expandedUrl = $state(null);
  let toolsCache = $state({});
  let toolsLoading = $state({});
  let toolSelection = $state({});

  $effect(() => {
    if (!isOpen) return;
    if (servers.length > 0) return;
    loading = true;
    fetch(REGISTRY_ENDPOINT)
      .then((r) => r.json())
      .then((d) => {
        if (d.error) error = d.error;
        else servers = d.servers || [];
      })
      .catch((e) => (error = e.message))
      .finally(() => (loading = false));
  });

  let addedSet = $derived(new Set(addedNames));

  let filtered = $derived.by(() => {
    const q = search.trim().toLowerCase();
    return servers.filter((s) => {
      if (filter === "authless" && s.oauth) return false;
      if (filter === "oauth" && !s.oauth) return false;
      if (!q) return true;
      return (
        (s.title || "").toLowerCase().includes(q) ||
        (s.description || "").toLowerCase().includes(q) ||
        (s.name || "").toLowerCase().includes(q)
      );
    });
  });

  async function fetchTools(server) {
    if (toolsCache[server.url]) return;
    toolsLoading = { ...toolsLoading, [server.url]: true };
    try {
      const r = await fetch(TOOLS_ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ url: server.url }),
      });
      const d = await r.json();
      const tools = d.tools || [];
      const fallback = Array.isArray(server.toolNames) ? server.toolNames : [];
      const toolNames = tools.length > 0 ? tools.map((t) => t.name) : fallback;
      toolsCache = {
        ...toolsCache,
        [server.url]: { tools, requiresAuth: !!d.requiresAuth, error: d.error },
      };
      toolSelection = {
        ...toolSelection,
        [server.url]: Object.fromEntries(toolNames.map((t) => [t, true])),
      };
    } catch (e) {
      toolsCache = { ...toolsCache, [server.url]: { tools: [], error: e.message } };
    } finally {
      toolsLoading = { ...toolsLoading, [server.url]: false };
    }
  }

  function expandServer(server) {
    if (expandedUrl === server.url) {
      expandedUrl = null;
      return;
    }
    expandedUrl = server.url;
    fetchTools(server);
  }

  function toggleTool(url, tool) {
    toolSelection = {
      ...toolSelection,
      [url]: { ...toolSelection[url], [tool]: !toolSelection[url]?.[tool] },
    };
  }

  function setAllTools(url, value) {
    const sel = toolSelection[url] || {};
    toolSelection = {
      ...toolSelection,
      [url]: Object.fromEntries(Object.keys(sel).map((t) => [t, value])),
    };
  }

  function confirmAdd(server) {
    const sel = toolSelection[server.url] || {};
    const enabled = Object.keys(sel).filter((t) => sel[t]);
    onAdd?.({
      name: server.slug || server.name,
      title: server.title,
      description: server.description,
      url: server.url,
      transport: server.transport,
      oauth: server.oauth,
      toolNames: enabled,
    });
    expandedUrl = null;
  }
</script>

<Modal {isOpen} {onClose} title="Browse MCP Marketplace" size="lg">
  <div class="flex flex-col gap-3">
    <div class="flex items-center gap-2">
      <input
        type="text"
        value={search}
        oninput={(e) => (search = e.currentTarget.value)}
        placeholder="Search by name or description..."
        class="flex-1 px-2 py-1.5 bg-surface rounded text-xs border border-border focus:outline-none focus:ring-1 focus:ring-primary/50"
      />
      <select
        value={filter}
        onchange={(e) => (filter = e.currentTarget.value)}
        class="px-2 py-1.5 bg-surface rounded text-xs border border-border focus:outline-none focus:ring-1 focus:ring-primary/50"
      >
        <option value="all">All</option>
        <option value="authless">Authless</option>
        <option value="oauth">OAuth</option>
      </select>
    </div>

    {#if error}
      <div class="px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-600">{error}</div>
    {/if}

    {#if loading}
      <div class="flex items-center gap-2 text-text-muted text-xs py-4 justify-center">
        <span class="material-symbols-outlined animate-spin text-[18px]">progress_activity</span>
        <span>Loading registry...</span>
      </div>
    {/if}

    {#if !loading}
      <div class="flex flex-col gap-1 max-h-[60vh] overflow-y-auto">
        {#if filtered.length === 0}
          <div class="text-center text-xs text-text-muted py-6">No servers match filter</div>
        {/if}
        {#each filtered as s (s.url)}
          {@const added = addedSet.has(s.slug || s.name)}
          {@const expanded = expandedUrl === s.url}
          {@const cache = toolsCache[s.url]}
          {@const isLoadingTools = toolsLoading[s.url]}
          {@const sel = toolSelection[s.url] || {}}
          {@const toolKeys = Object.keys(sel)}
          {@const selectedCount = Object.values(sel).filter(Boolean).length}
          <div class="rounded border border-transparent hover:border-border">
            <div class="flex items-start gap-2 px-2 py-2 hover:bg-black/5 dark:hover:bg-white/5">
              {#if s.iconUrl}
                <img
                  src={s.iconUrl}
                  alt=""
                  class="size-7 rounded shrink-0 object-contain"
                  onerror={(e) => {
                    e.currentTarget.style.display = "none";
                  }}
                  loading="lazy"
                  decoding="async"
                />
              {:else}
                <div class="size-7 rounded bg-surface shrink-0"></div>
              {/if}
              <div class="flex-1 min-w-0">
                <div class="flex items-center gap-1.5 flex-wrap">
                  <span class="font-medium text-xs">{s.title}</span>
                  {#if s.oauth}
                    <span class="px-1 py-0.5 text-[9px] rounded bg-amber-500/10 text-amber-600">OAuth</span>
                  {:else}
                    <span class="px-1 py-0.5 text-[9px] rounded bg-green-500/10 text-green-600">Authless</span>
                  {/if}
                  {#if s.toolCount > 0}
                    <span class="text-[10px] text-text-muted">{s.toolCount} tools</span>
                  {/if}
                </div>
                {#if s.description}
                  <p class="text-[10px] text-text-muted line-clamp-2 mt-0.5">{s.description}</p>
                {/if}
              </div>
              <button
                type="button"
                onclick={() => (added ? null : expandServer(s))}
                disabled={added}
                class={`shrink-0 px-2 py-1 rounded text-[10px] font-medium transition-colors ${
                  added
                    ? "bg-green-500/10 text-green-600 cursor-default"
                    : expanded
                      ? "bg-surface border border-border text-text-muted hover:bg-black/5"
                      : "bg-brand-500/10 border border-brand-500/40 text-primary hover:bg-brand-500/20"
                }`}
              >
                {added ? "Added" : expanded ? "Cancel" : "+ Add"}
              </button>
            </div>
            {#if expanded}
              <div class="px-3 py-2 bg-surface/40 border-t border-border flex flex-col gap-2">
                {#if isLoadingTools}
                  <div class="flex items-center gap-2 text-text-muted text-[10px] py-1">
                    <span class="material-symbols-outlined animate-spin text-[14px]">progress_activity</span>
                    <span>Probing server for tools...</span>
                  </div>
                {/if}
                {#if !isLoadingTools && cache?.requiresAuth}
                  <p class="text-[10px] text-amber-600 bg-amber-500/10 px-2 py-1 rounded">
                    🔐 OAuth required. Add now and authenticate after Apply; tool list will be discovered after first connect.
                  </p>
                {/if}
                {#if !isLoadingTools && cache?.error && !cache?.requiresAuth}
                  <p class="text-[10px] text-red-600 bg-red-500/10 px-2 py-1 rounded">Probe failed: {cache.error}</p>
                {/if}
                {#if !isLoadingTools && toolKeys.length === 0 && !cache?.requiresAuth && !cache?.error}
                  <p class="text-[10px] text-text-muted">No tools advertised by server.</p>
                {/if}
                {#if !isLoadingTools && toolKeys.length > 0}
                  <div class="flex items-center justify-between">
                    <span class="text-[10px] text-text-muted">{selectedCount}/{toolKeys.length} tools enabled</span>
                    <div class="flex gap-1">
                      <button type="button" onclick={() => setAllTools(s.url, true)} class="text-[10px] text-primary hover:underline">All</button>
                      <span class="text-[10px] text-text-muted">·</span>
                      <button type="button" onclick={() => setAllTools(s.url, false)} class="text-[10px] text-primary hover:underline">None</button>
                    </div>
                  </div>
                  <div class="grid grid-cols-2 gap-1 max-h-40 overflow-y-auto">
                    {#each toolKeys as t (t)}
                      <label class="flex items-center gap-1.5 text-[10px] cursor-pointer hover:bg-black/5 dark:hover:bg-white/5 px-1 rounded">
                        <input
                          type="checkbox"
                          checked={!!sel[t]}
                          onchange={() => toggleTool(s.url, t)}
                          class="size-3"
                        />
                        <span class="truncate">{t}</span>
                      </label>
                    {/each}
                  </div>
                {/if}
                <button
                  type="button"
                  onclick={() => confirmAdd(s)}
                  class="self-end px-2 py-1 rounded text-[10px] font-medium bg-[#e56a4a] text-white hover:bg-[#c24a2f]"
                >
                  ✓ Confirm Add
                </button>
              </div>
            {/if}
          </div>
        {/each}
      </div>
    {/if}

    <div class="text-[10px] text-text-muted text-right">
      {filtered.length} of {servers.length} servers
    </div>
  </div>
</Modal>
