<script>
  import { untrack } from "svelte";
  import Card from "$lib/shared/components/Card.svelte";
  import Button from "$lib/shared/components/Button.svelte";
  import Drawer from "$lib/shared/components/Drawer.svelte";
  import Pagination from "$lib/shared/components/Pagination.svelte";
  import { cn } from "$lib/shared/utils/cn";
  import { AI_PROVIDERS, getProviderByAlias } from "$lib/shared/constants/providers";
  import { getInputTokens, getOutputTokens, getCachedTokens, getCacheCreationTokens } from "./tokenDisplay";

  let providerNameCacheGlobal = null;
  let providerNodesCacheGlobal = null;

  async function fetchProviderNames() {
    if (providerNameCacheGlobal && providerNodesCacheGlobal) {
      return { providerNameCache: providerNameCacheGlobal, providerNodesCache: providerNodesCacheGlobal };
    }

    const nodesRes = await fetch("/api/provider-nodes");
    const nodesData = await nodesRes.json();
    const nodes = nodesData.nodes || [];
    providerNodesCacheGlobal = {};

    for (const node of nodes) {
      providerNodesCacheGlobal[node.id] = node.name;
    }

    providerNameCacheGlobal = {
      ...AI_PROVIDERS,
      ...providerNodesCacheGlobal,
    };

    return { providerNameCache: providerNameCacheGlobal, providerNodesCache: providerNodesCacheGlobal };
  }

  function getProviderName(providerId, cache) {
    if (!providerId) return providerId;
    if (!cache) return providerId;

    const cached = cache[providerId];
    if (typeof cached === "string") return cached;
    if (cached?.name) return cached.name;

    const providerConfig = getProviderByAlias(providerId) || AI_PROVIDERS[providerId];
    return providerConfig?.name || providerId;
  }

  let details = $state([]);
  let pagination = $state({
    page: 1,
    pageSize: 20,
    totalItems: 0,
    totalPages: 0,
  });
  let loading = $state(false);
  let selectedDetail = $state(null);
  let isDrawerOpen = $state(false);
  let providers = $state([]);
  let providerNameCache = $state(null);
  let filters = $state({
    provider: "",
    startDate: "",
    endDate: "",
  });

  // Collapsible section open state inside drawer
  let openSections = $state({
    req: true,
    providerReq: false,
    providerRes: false,
    res: true,
  });

  async function fetchProviders() {
    try {
      const res = await fetch("/api/usage/providers");
      const data = await res.json();
      providers = data.providers || [];

      const cache = await fetchProviderNames();
      providerNameCache = cache.providerNameCache;
    } catch (error) {
      console.error("Failed to fetch providers:", error);
    }
  }

  async function fetchDetails(pageNum, pageSize, currentFilters) {
    loading = true;
    try {
      const params = new URLSearchParams({
        page: pageNum.toString(),
        pageSize: pageSize.toString(),
      });
      if (currentFilters.provider) params.append("provider", currentFilters.provider);
      if (currentFilters.startDate) params.append("startDate", currentFilters.startDate);
      if (currentFilters.endDate) params.append("endDate", currentFilters.endDate);

      const res = await fetch(`/api/usage/request-details?${params}`);
      const data = await res.json();

      details = data.details || [];
      pagination = { ...pagination, ...data.pagination };
    } catch (error) {
      console.error("Failed to fetch request details:", error);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    untrack(() => {
      fetchProviders();
    });
  });

  $effect(() => {
    const p = pagination.page;
    const ps = pagination.pageSize;
    const f = { provider: filters.provider, startDate: filters.startDate, endDate: filters.endDate };
    untrack(() => {
      fetchDetails(p, ps, f);
    });
  });

  function handleViewDetail(detail) {
    selectedDetail = detail;
    openSections = { req: true, providerReq: false, providerRes: false, res: true };
    isDrawerOpen = true;
  }

  function handlePageChange(newPage) {
    pagination = { ...pagination, page: newPage };
  }

  function handlePageSizeChange(newPageSize) {
    pagination = { ...pagination, pageSize: newPageSize, page: 1 };
  }

  function handleClearFilters() {
    filters = { provider: "", startDate: "", endDate: "" };
  }
</script>

{#snippet collapsible(key, title, icon, content)}
  <div class="border border-black/5 dark:border-white/5 rounded-lg overflow-hidden">
    <button
      type="button"
      onclick={() => (openSections = { ...openSections, [key]: !openSections[key] })}
      class="w-full flex items-center justify-between p-3 bg-black/[0.02] dark:bg-white/[0.02] hover:bg-black/[0.04] dark:hover:bg-white/[0.04] transition-colors"
    >
      <div class="flex items-center gap-2">
        {#if icon}
          <span class="material-symbols-outlined text-[18px] text-text-muted">{icon}</span>
        {/if}
        <span class="font-semibold text-sm text-text-main">{title}</span>
      </div>
      <span class={cn("material-symbols-outlined text-[20px] text-text-muted transition-transform duration-200", openSections[key] ? "rotate-90" : "")}>
        chevron_right
      </span>
    </button>

    {#if openSections[key]}
      <div class="p-4 border-t border-black/5 dark:border-white/5">
        {@render content()}
      </div>
    {/if}
  </div>
{/snippet}

<div class="flex min-w-0 flex-col gap-6">
  <Card padding="md">
    <div class="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-4">
      <div class="flex min-w-0 flex-col gap-2">
        <label for="provider-filter" class="text-sm font-medium text-text-main">Provider</label>
        <select
          id="provider-filter"
          value={filters.provider}
          onchange={(e) => (filters = { ...filters, provider: e.currentTarget.value })}
          class={cn(
            "h-9 px-3 rounded-full lg-inset",
            "text-sm text-text-main focus:outline-none focus:ring-2 focus:ring-primary/30",
            "w-full min-w-0 cursor-pointer"
          )}
        >
          <option value="">All Providers</option>
          {#each providers as provider (provider.id)}
            <option value={provider.id}>{provider.name}</option>
          {/each}
        </select>
      </div>

      <div class="flex min-w-0 flex-col gap-2">
        <label for="start-date-filter" class="text-sm font-medium text-text-main">Start Date</label>
        <input
          id="start-date-filter"
          type="datetime-local"
          value={filters.startDate}
          oninput={(e) => (filters = { ...filters, startDate: e.currentTarget.value })}
          class={cn(
            "h-9 px-3 rounded-full lg-inset",
            "w-full min-w-0 text-sm text-text-main focus:outline-none focus:ring-2 focus:ring-primary/30"
          )}
        />
      </div>

      <div class="flex min-w-0 flex-col gap-2">
        <label for="end-date-filter" class="text-sm font-medium text-text-main">End Date</label>
        <input
          id="end-date-filter"
          type="datetime-local"
          value={filters.endDate}
          oninput={(e) => (filters = { ...filters, endDate: e.currentTarget.value })}
          class={cn(
            "h-9 px-3 rounded-full lg-inset",
            "w-full min-w-0 text-sm text-text-main focus:outline-none focus:ring-2 focus:ring-primary/30"
          )}
        />
      </div>

      <div class="flex min-w-0 flex-col gap-2 sm:col-span-2 lg:col-span-1">
        <span class="hidden text-sm font-medium text-text-main opacity-0 lg:block" aria-hidden="true">Clear</span>
        <Button
          variant="ghost"
          onClick={handleClearFilters}
          disabled={!filters.provider && !filters.startDate && !filters.endDate}
          className="w-full"
        >
          Clear Filters
        </Button>
      </div>
    </div>
  </Card>

  <Card padding="none">
    <div class="overflow-x-auto">
      <table class="w-full min-w-[880px]">
        <thead>
          <tr class="border-b border-black/5 dark:border-white/5">
            <th class="text-left p-4 text-sm font-semibold text-text-main">Timestamp</th>
            <th class="text-left p-4 text-sm font-semibold text-text-main">Model</th>
            <th class="text-left p-4 text-sm font-semibold text-text-main">Provider</th>
            <th class="text-right p-4 text-sm font-semibold text-text-main">Input Tokens</th>
            <th class="text-right p-4 text-sm font-semibold text-text-main">Cached</th>
            <th class="text-right p-4 text-sm font-semibold text-text-main">Cache Creation</th>
            <th class="text-right p-4 text-sm font-semibold text-text-main">Output Tokens</th>
            <th class="text-left p-4 text-sm font-semibold text-text-main">Latency</th>
            <th class="text-center p-4 text-sm font-semibold text-text-main">Action</th>
          </tr>
        </thead>
        <tbody>
          {#if loading}
            <tr>
              <td colspan={9} class="p-8 text-center text-text-muted">
                <div class="flex items-center justify-center gap-2">
                  <span class="material-symbols-outlined animate-spin text-[20px]">progress_activity</span>
                  Loading...
                </div>
              </td>
            </tr>
          {:else if details.length === 0}
            <tr>
              <td colspan={9} class="p-8 text-center text-text-muted">
                No request details found
              </td>
            </tr>
          {:else}
            {#each details as detail, index (`${detail.id}-${index}`)}
              <tr class="border-b border-black/5 dark:border-white/5 last:border-b-0 hover:bg-black/[0.02] dark:hover:bg-white/[0.02] transition-colors">
                <td class="whitespace-nowrap p-4 text-sm text-text-main">
                  {new Date(detail.timestamp).toLocaleString()}
                </td>
                <td class="max-w-[260px] truncate p-4 font-mono text-sm text-text-main">
                  {detail.model}
                </td>
                <td class="max-w-[180px] truncate p-4 text-sm text-text-main">
                  <span class="font-medium">
                    {getProviderName(detail.provider, providerNameCache)}
                  </span>
                </td>
                <td class="p-4 text-sm text-text-main text-right font-mono">
                  {getInputTokens(detail.tokens).toLocaleString()}
                </td>
                <td class="p-4 text-sm text-text-main text-right font-mono">
                  {getCachedTokens(detail.tokens) > 0 ? getCachedTokens(detail.tokens).toLocaleString() : "—"}
                </td>
                <td class="p-4 text-sm text-text-main text-right font-mono">
                  {getCacheCreationTokens(detail.tokens) > 0 ? getCacheCreationTokens(detail.tokens).toLocaleString() : "—"}
                </td>
                <td class="p-4 text-sm text-text-main text-right font-mono">
                  {getOutputTokens(detail.tokens).toLocaleString()}
                </td>
                <td class="p-4 text-sm text-text-muted">
                  <div class="flex flex-col gap-0.5">
                    <div>TTFT: <span class="font-mono">{detail.latency?.ttft || 0}ms</span></div>
                    <div>Total: <span class="font-mono">{detail.latency?.total || 0}ms</span></div>
                  </div>
                </td>
                <td class="p-4 text-center">
                  <Button variant="outline" size="sm" onClick={() => handleViewDetail(detail)}>
                    Detail
                  </Button>
                </td>
              </tr>
            {/each}
          {/if}
        </tbody>
      </table>
    </div>

    {#if !loading && details.length > 0}
      <div class="border-t border-black/5 dark:border-white/5">
        <Pagination
          currentPage={pagination.page}
          pageSize={pagination.pageSize}
          totalItems={pagination.totalItems}
          onPageChange={handlePageChange}
          onPageSizeChange={handlePageSizeChange}
        />
      </div>
    {/if}
  </Card>

  <Drawer
    isOpen={isDrawerOpen}
    onClose={() => (isDrawerOpen = false)}
    title="Request Details"
    width="lg"
  >
    {#if selectedDetail}
      <div class="space-y-6">
        <div class="grid min-w-0 grid-cols-1 gap-4 text-sm sm:grid-cols-2">
          <div>
            <span class="text-text-muted">ID:</span>{" "}
            <span class="break-all font-mono text-text-main">{selectedDetail.id}</span>
          </div>
          <div>
            <span class="text-text-muted">Timestamp:</span>{" "}
            <span class="text-text-main">{new Date(selectedDetail.timestamp).toLocaleString()}</span>
          </div>
          <div>
            <span class="text-text-muted">Provider:</span>{" "}
            <span class="text-text-main font-medium">{getProviderName(selectedDetail.provider, providerNameCache)}</span>
          </div>
          <div>
            <span class="text-text-muted">Model:</span>{" "}
            <span class="text-text-main font-mono">{selectedDetail.model}</span>
          </div>
          <div>
            <span class="text-text-muted">Status:</span>{" "}
            <span class={cn("font-medium", selectedDetail.status === "success" ? "text-green-600" : "text-red-600")}>
              {selectedDetail.status}
            </span>
          </div>
          <div>
            <span class="text-text-muted">Latency:</span>{" "}
            <span class="text-text-main font-mono">
              TTFT {selectedDetail.latency?.ttft || 0}ms / Total {selectedDetail.latency?.total || 0}ms
            </span>
          </div>
          <div>
            <span class="text-text-muted">Input Tokens:</span>{" "}
            <span class="text-text-main font-mono">
              {getInputTokens(selectedDetail.tokens).toLocaleString()}
            </span>
          </div>
          {#if getCachedTokens(selectedDetail.tokens) > 0}
            <div>
              <span class="text-text-muted">Cached Tokens:</span>{" "}
              <span class="text-text-main font-mono">
                {getCachedTokens(selectedDetail.tokens).toLocaleString()}
              </span>
            </div>
          {/if}
          {#if getCacheCreationTokens(selectedDetail.tokens) > 0}
            <div>
              <span class="text-text-muted">Cache Creation:</span>{" "}
              <span class="text-text-main font-mono">
                {getCacheCreationTokens(selectedDetail.tokens).toLocaleString()}
              </span>
            </div>
          {/if}
          <div>
            <span class="text-text-muted">Output Tokens:</span>{" "}
            <span class="text-text-main font-mono">
              {getOutputTokens(selectedDetail.tokens).toLocaleString()}
            </span>
          </div>
        </div>

        {#if selectedDetail.pxpipe}
          <div class="rounded-lg border border-black/5 dark:border-white/5 p-4">
            <div class="flex items-center gap-2 mb-2">
              <span class="material-symbols-outlined text-[18px] text-text-muted">image</span>
              <span class="font-semibold text-sm text-text-main">PXPIPE</span>
              <span class={cn("text-xs px-2 py-0.5 rounded", selectedDetail.pxpipe.applied ? "bg-green-500/15 text-green-600" : "bg-amber-500/15 text-amber-600")}>
                {selectedDetail.pxpipe.applied ? "Activated" : "Skipped"}
              </span>
            </div>
            {#if selectedDetail.pxpipe.applied}
              <div class="grid grid-cols-2 gap-2 text-sm sm:grid-cols-4">
                <div>
                  <span class="text-text-muted block text-xs">Original (est.)</span>
                  <span class="font-mono">{(selectedDetail.pxpipe.tokensBeforeEst || 0).toLocaleString()} tokens</span>
                </div>
                <div>
                  <span class="text-text-muted block text-xs">Compressed (est.)</span>
                  <span class="font-mono">{(selectedDetail.pxpipe.tokensAfterEst || 0).toLocaleString()} tokens</span>
                </div>
                <div>
                  <span class="text-text-muted block text-xs">Saved</span>
                  <span class="font-mono text-green-600">{selectedDetail.pxpipe.savedPct || 0}%</span>
                </div>
                <div>
                  <span class="text-text-muted block text-xs">Images</span>
                  <span class="font-mono">{selectedDetail.pxpipe.imageCount || 0} ({selectedDetail.pxpipe.durationMs || 0}ms)</span>
                </div>
              </div>
            {:else}
              <p class="text-sm text-text-muted">
                Reason: <span class="font-mono">{selectedDetail.pxpipe.reason}</span>
                {selectedDetail.pxpipe.detail ? ` — ${selectedDetail.pxpipe.detail}` : ""}
              </p>
            {/if}
          </div>
        {/if}

        <div class="space-y-4">
          {#snippet reqContent()}
            <pre class="max-h-[300px] max-w-full overflow-auto rounded-lg border border-black/5 bg-black/5 p-3 font-mono text-xs text-text-main dark:border-white/5 dark:bg-white/5 sm:p-4">{JSON.stringify(selectedDetail.request, null, 2)}</pre>
          {/snippet}
          {@render collapsible("req", "1. Client Request (Input)", "input", reqContent)}

          {#if selectedDetail.providerRequest}
            {#snippet provReqContent()}
              <pre class="max-h-[300px] max-w-full overflow-auto rounded-lg border border-black/5 bg-black/5 p-3 font-mono text-xs text-text-main dark:border-white/5 dark:bg-white/5 sm:p-4">{JSON.stringify(selectedDetail.providerRequest, null, 2)}</pre>
            {/snippet}
            {@render collapsible("providerReq", "2. Provider Request (Translated)", "translate", provReqContent)}
          {/if}

          {#if selectedDetail.providerResponse}
            {#snippet provResContent()}
              <pre class="max-h-[300px] max-w-full overflow-auto rounded-lg border border-black/5 bg-black/5 p-3 font-mono text-xs text-text-main dark:border-white/5 dark:bg-white/5 sm:p-4">{typeof selectedDetail.providerResponse === "object" ? JSON.stringify(selectedDetail.providerResponse, null, 2) : selectedDetail.providerResponse}</pre>
            {/snippet}
            {@render collapsible("providerRes", "3. Provider Response (Raw)", "data_object", provResContent)}
          {/if}

          {#snippet resContent()}
            {#if selectedDetail.response?.thinking}
              <div class="mb-4">
                <h4 class="font-semibold text-text-main mb-2 flex items-center gap-2 text-xs uppercase tracking-wide opacity-70">
                  <span class="material-symbols-outlined text-[16px]">psychology</span>
                  Thinking Process
                </h4>
                <pre class="max-h-[200px] max-w-full overflow-auto rounded-lg border border-amber-200 bg-amber-50 p-3 font-mono text-xs text-amber-900 dark:border-amber-800 dark:bg-amber-950/30 dark:text-amber-100 sm:p-4">{selectedDetail.response.thinking}</pre>
              </div>
            {/if}

            <h4 class="font-semibold text-text-main mb-2 text-xs uppercase tracking-wide opacity-70">
              Content
            </h4>
            <pre class="max-h-[300px] max-w-full overflow-auto rounded-lg border border-black/5 bg-black/5 p-3 font-mono text-xs text-text-main dark:border-white/5 dark:bg-white/5 sm:p-4">{selectedDetail.response?.content || "[No content]"}</pre>
          {/snippet}
          {@render collapsible("res", "4. Client Response (Final)", "output", resContent)}
        </div>
      </div>
    {/if}
  </Drawer>
</div>
