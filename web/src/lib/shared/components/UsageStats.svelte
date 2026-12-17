<script>
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { FREE_PROVIDERS, AI_PROVIDERS } from "$lib/shared/constants/providers";
  import Badge from "./Badge.svelte";
  import Card from "./Card.svelte";
  import Skeleton from "./Skeleton.svelte";
  import UsageStatsSkeleton from "./UsageStatsSkeleton.svelte";
  import OverviewCards from "../../../routes/dashboard/usage/components/OverviewCards.svelte";
  import UsageTable, { fmt, fmtTime } from "../../../routes/dashboard/usage/components/UsageTable.svelte";
  import { buildUsageGroups } from "$lib/shared/utils/usageGrouping";

  function isLLMProvider(id) {
    const p = AI_PROVIDERS[id];
    if (!p?.serviceKinds) return true;
    return p.serviceKinds.includes("llm");
  }

  const TOPOLOGY_SKELETON_NODES = [
    { left: "24%", top: "24%" },
    { left: "76%", top: "24%" },
    { left: "24%", top: "76%" },
    { left: "76%", top: "76%" },
  ];
  const BAR_HEIGHTS = [45, 72, 55, 88, 62, 78, 50, 68];

  const MODEL_COLUMNS = [
    { field: "rawModel", label: "Model" },
    { field: "provider", label: "Provider" },
    { field: "requests", label: "Requests", align: "right" },
    { field: "lastUsed", label: "Last", align: "right" },
  ];

  const ACCOUNT_COLUMNS = [
    { field: "rawModel", label: "Model" },
    { field: "provider", label: "Provider" },
    { field: "accountName", label: "Account" },
    { field: "requests", label: "Requests", align: "right" },
    { field: "lastUsed", label: "Last", align: "right" },
  ];

  const API_KEY_COLUMNS = [
    { field: "keyName", label: "API Key Name" },
    { field: "rawModel", label: "Model" },
    { field: "provider", label: "Provider" },
    { field: "requests", label: "Requests", align: "right" },
    { field: "lastUsed", label: "Last", align: "right" },
  ];

  const ENDPOINT_COLUMNS = [
    { field: "endpoint", label: "Endpoint" },
    { field: "rawModel", label: "Model" },
    { field: "provider", label: "Provider" },
    { field: "requests", label: "Requests", align: "right" },
    { field: "lastUsed", label: "Last", align: "right" },
  ];

  const MIN_ACTIVITY_FLASH_MS = 120;

  const TABLE_OPTIONS = [
    { value: "model", label: "Usage by Model" },
    { value: "account", label: "Usage by Account" },
    { value: "apiKey", label: "Usage by API Key" },
    { value: "endpoint", label: "Usage by Endpoint" },
  ];

  const PERIODS = [
    { value: "today", label: "Today" },
    { value: "24h", label: "24h" },
    { value: "7d", label: "7D" },
    { value: "30d", label: "30D" },
    { value: "60d", label: "60D" },
    { value: "all", label: "All" },
  ];

  function timeAgo(timestamp, _tick) {
    const diff = Math.floor((Date.now() - new Date(timestamp)) / 1000);
    if (diff < 60) return `${diff}s ago`;
    if (diff < 3600) return `${Math.floor(diff / 60)}m ago`;
    if (diff < 86400) return `${Math.floor(diff / 3600)}h ago`;
    return `${Math.floor(diff / 86400)}d ago`;
  }

  let { period: periodProp = undefined, setPeriod: setPeriodProp = undefined, hidePeriodSelector = false } = $props();

  let ProviderTopologyComp = $state(null);
  let UsageChartComp = $state(null);
  let ProviderBarChartComp = $state(null);
  let TopModelsChartComp = $state(null);

  let periodStats = $state(null);
  let liveStats = $state(null);
  let activeProviders = $state([]);
  let loading = $state(true);
  let fetching = $state(false);
  let tableView = $state("model");
  let viewMode = $state("costs");
  let providers = $state([]);
  let periodLocal = $state("today");
  let clockTick = $state(0);
  let isInitialLoad = true;

  let period = $derived(periodProp ?? periodLocal);
  function setPeriod(val) {
    if (setPeriodProp) setPeriodProp(val);
    else periodLocal = val;
  }

  let sortBy = $derived(page.url.searchParams.get("sortBy") || "rawModel");
  let sortOrder = $derived(page.url.searchParams.get("sortOrder") || "asc");
  let stats = $derived(periodStats);

  // Lazy-load heavy chart & topology components
  $effect(() => {
    import("../../../routes/dashboard/usage/components/ProviderTopology.svelte")
      .then((m) => (ProviderTopologyComp = m.default))
      .catch(() => {});
    import("../../../routes/dashboard/usage/components/UsageChart.svelte")
      .then((m) => (UsageChartComp = m.default))
      .catch(() => {});
    import("../../../routes/dashboard/usage/components/ProviderBarChart.svelte")
      .then((m) => (ProviderBarChartComp = m.default))
      .catch(() => {});
    import("../../../routes/dashboard/usage/components/TopModelsChart.svelte")
      .then((m) => (TopModelsChartComp = m.default))
      .catch(() => {});
  });

  // Shared 1-second clock for relative timestamps in RecentRequests
  $effect(() => {
    const id = setInterval(() => {
      clockTick += 1;
    }, 1000);
    return () => clearInterval(id);
  });

  // Fetch connected providers once
  $effect(() => {
    Promise.all([
      fetch("/api/providers").then((r) => (r.ok ? r.json() : null)),
      fetch("/api/provider-nodes").then((r) => (r.ok ? r.json() : null)),
    ])
      .then(([d, nodesData]) => {
        const nodeNameMap = {};
        for (const node of nodesData?.nodes || []) {
          nodeNameMap[node.id] = node.name;
        }
        const seen = new Set();
        const unique = (d?.connections || [])
          .filter((c) => {
            if (c.isActive === false) return false;
            if (!isLLMProvider(c.provider)) return false;
            if (AI_PROVIDERS[c.provider]?.hidden) return false;
            if (seen.has(c.provider)) return false;
            seen.add(c.provider);
            return true;
          })
          .map((c) => ({
            ...c,
            nodeName: nodeNameMap[c.provider] || null,
          }));
        const noAuthProviders = Object.values(FREE_PROVIDERS)
          .filter((p) => p.noAuth && !p.hidden && !seen.has(p.id) && isLLMProvider(p.id))
          .map((p) => ({ provider: p.id, name: p.name }));
        providers = [...unique, ...noAuthProviders];
      })
      .catch(() => {});
  });

  // Fetch filtered stats via REST when period changes
  $effect(() => {
    const currentPeriod = period;
    if (isInitialLoad) {
      isInitialLoad = false;
      loading = true;
    } else {
      fetching = true;
    }

    fetch(`/api/usage/stats?period=${currentPeriod}`)
      .then((r) => (r.ok ? r.json() : null))
      .then((data) => {
        if (data) {
          periodStats = data;
        }
      })
      .catch(() => {})
      .finally(() => {
        loading = false;
        fetching = false;
      });
  });

  // Keep live activity independent of slower period requests
  $effect(() => {
    const es = new EventSource("/api/usage/stream");
    const visibleUntil = new Map();
    let timer;
    let frameId = 0;
    let queued = null;
    let lastPendingKey = null;
    let lastRecentKey = null;
    let lastErrorProvider = null;

    const applyLive = () => {
      frameId = 0;
      const data = queued;
      queued = null;
      if (!data) return;

      const pendingKey = JSON.stringify(data.pending ?? {});
      const recentKey = JSON.stringify(data.recentRequests ?? []);
      const errorProvider = data.errorProvider ?? "";
      const patch = {};
      if (pendingKey !== lastPendingKey) {
        lastPendingKey = pendingKey;
        patch.pending = data.pending;
      }
      if (recentKey !== lastRecentKey) {
        lastRecentKey = recentKey;
        patch.recentRequests = data.recentRequests;
      }
      if (errorProvider !== lastErrorProvider) {
        lastErrorProvider = errorProvider;
        patch.errorProvider = errorProvider;
      }
      if (Object.keys(patch).length === 0) return;
      liveStats = { ...(liveStats || {}), ...patch };
    };

    const showActivity = (active) => {
      clearTimeout(timer);
      const now = performance.now();
      let next = Infinity;
      for (const id of active) {
        if (!visibleUntil.has(id)) visibleUntil.set(id, now + MIN_ACTIVITY_FLASH_MS);
      }
      for (const [id, until] of visibleUntil) {
        if (active.has(id)) continue;
        if (until <= now) visibleUntil.delete(id);
        else next = Math.min(next, until);
      }
      activeProviders = [...visibleUntil.keys()];
      if (next < Infinity) timer = setTimeout(() => showActivity(active), next - now);
    };

    es.addEventListener("activity", (event) => {
      try {
        const list = JSON.parse(event.data);
        if (Array.isArray(list) && list.every((id) => typeof id === "string")) {
          showActivity(new Set(list));
        }
      } catch (err) {
        console.error("[SSE CLIENT] Invalid activity:", err);
      }
    });

    es.onmessage = (e) => {
      try {
        queued = JSON.parse(e.data);
        if (!frameId) frameId = requestAnimationFrame(applyLive);
      } catch (err) {
        console.error("[SSE CLIENT] parse error:", err);
      }
    };

    es.onerror = () => {
      clearTimeout(timer);
      if (frameId) {
        cancelAnimationFrame(frameId);
        frameId = 0;
      }
      queued = null;
      visibleUntil.clear();
      activeProviders = [];
      lastPendingKey = "{}";
      lastErrorProvider = "";
      liveStats = { ...(liveStats || {}), pending: {}, errorProvider: "" };
    };

    return () => {
      clearTimeout(timer);
      if (frameId) cancelAnimationFrame(frameId);
      es.close();
    };
  });

  function toggleSort(_tableType, field) {
    const params = new URLSearchParams(page.url.searchParams.toString());
    if (params.get("sortBy") === field) {
      params.set("sortOrder", params.get("sortOrder") === "asc" ? "desc" : "asc");
    } else {
      params.set("sortBy", field);
      params.set("sortOrder", "asc");
    }
    goto(`?${params.toString()}`, { replaceState: true, noScroll: true, keepFocus: true });
  }

  let activeTableConfig = $derived.by(() => {
    if (!stats) return null;
    switch (tableView) {
      case "model": {
        const pendingMap = liveStats?.pending?.byModel || stats.pending?.byModel || {};
        return {
          mode: "model",
          columns: MODEL_COLUMNS,
          groupedData: buildUsageGroups(stats.byModel, pendingMap, sortBy, sortOrder, "rawModel"),
          storageKey: "usage-stats:expanded-models",
          emptyMessage: "No usage recorded yet.",
        };
      }
      case "account": {
        const pendingMap = {};
        const accountPending = liveStats?.pending?.byAccount || stats.pending?.byAccount;
        if (accountPending) {
          Object.entries(stats.byAccount || {}).forEach(([accountKey, data]) => {
            const connPending = accountPending[data.connectionId];
            if (connPending) {
              const modelKey = data.provider ? `${data.rawModel} (${data.provider})` : data.rawModel;
              pendingMap[accountKey] = connPending[modelKey] || 0;
            }
          });
        }
        return {
          mode: "account",
          columns: ACCOUNT_COLUMNS,
          groupedData: buildUsageGroups(stats.byAccount, pendingMap, sortBy, sortOrder, "accountName"),
          storageKey: "usage-stats:expanded-accounts",
          emptyMessage: "No account-specific usage recorded yet.",
        };
      }
      case "apiKey": {
        return {
          mode: "apiKey",
          columns: API_KEY_COLUMNS,
          groupedData: buildUsageGroups(stats.byApiKey, {}, sortBy, sortOrder, "keyName"),
          storageKey: "usage-stats:expanded-apikeys",
          emptyMessage: "No API key usage recorded yet.",
        };
      }
      case "endpoint":
      default: {
        return {
          mode: "endpoint",
          columns: ENDPOINT_COLUMNS,
          groupedData: buildUsageGroups(stats.byEndpoint, {}, sortBy, sortOrder, "endpoint"),
          storageKey: "usage-stats:expanded-endpoints",
          emptyMessage: "No endpoint usage recorded yet.",
        };
      }
    }
  });

  let recentRequests = $derived(liveStats?.recentRequests ?? periodStats?.recentRequests ?? []);
  let currentErrorProvider = $derived(liveStats?.errorProvider ?? periodStats?.errorProvider ?? "");
</script>

{#snippet topologySkeleton()}
  <div class="relative h-[320px] w-full min-w-0 overflow-hidden rounded-[14px] lg-surface lg-pane-flow sm:h-[480px]">
    <Skeleton class="absolute left-1/2 top-1/2 h-14 w-32 -translate-x-1/2 -translate-y-1/2 rounded-[16px]" />
    {#each TOPOLOGY_SKELETON_NODES as pos, i (i)}
      <Skeleton
        class="absolute h-11 w-24 -translate-x-1/2 -translate-y-1/2 rounded-[14px] sm:w-28"
        style={`left: ${pos.left}; top: ${pos.top};`}
      />
    {/each}
  </div>
{/snippet}

{#snippet usageChartSkeleton()}
  <Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
    <Skeleton class="h-9 w-48 rounded-full" />
    <div class="flex w-full items-end gap-2 px-2 pb-3 h-[220px]">
      {#each Array.from({ length: 12 }, (_, i) => i) as i (i)}
        <Skeleton class="flex-1 rounded-[6px]" style={`height: ${BAR_HEIGHTS[i % BAR_HEIGHTS.length]}%;`} />
      {/each}
    </div>
  </Card>
{/snippet}

{#snippet breakdownChartSkeleton()}
  <Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
    <div class="flex items-center justify-between gap-2">
      <Skeleton class="h-4 w-24" />
      <Skeleton class="h-7 w-24 rounded-full" />
    </div>
    <div class="flex w-full items-end gap-2 px-2 pb-3 h-[180px]">
      {#each Array.from({ length: 7 }, (_, i) => i) as i (i)}
        <Skeleton class="flex-1 rounded-[6px]" style={`height: ${BAR_HEIGHTS[i % BAR_HEIGHTS.length]}%;`} />
      {/each}
    </div>
  </Card>
{/snippet}

{#snippet spinner()}
  <div class="flex items-center justify-center py-12 text-text-muted">
    <span class="material-symbols-outlined text-[32px] animate-spin">progress_activity</span>
  </div>
{/snippet}

{#snippet livePanel()}
  <div class="grid min-w-0 grid-cols-1 items-stretch gap-2 lg:grid-cols-[minmax(0,2fr)_minmax(280px,1fr)]">
    {#if ProviderTopologyComp}
      <ProviderTopologyComp
        {providers}
        {activeProviders}
        errorProvider={currentErrorProvider}
      />
    {:else}
      {@render topologySkeleton()}
    {/if}

    <Card class="flex min-w-0 flex-col overflow-hidden" padding="sm" style="height: 480px;">
      <div class="px-1 py-2 border-b border-border shrink-0">
        <span class="text-xs font-semibold text-text-muted uppercase tracking-wide">Recent Requests</span>
      </div>

      {#if !recentRequests.length}
        <div class="flex-1 flex items-center justify-center text-text-muted text-sm">No requests yet.</div>
      {:else}
        <div class="flex-1 overflow-y-auto">
          <table class="w-full min-w-[300px] border-collapse text-xs">
            <thead class="sticky top-0 bg-bg z-10">
              <tr class="border-b border-border">
                <th class="py-1.5 text-left font-semibold text-text-muted w-2"></th>
                <th class="py-1.5 text-left font-semibold text-text-muted">Model</th>
                <th class="py-1.5 text-right font-semibold text-text-muted whitespace-nowrap">In / Out</th>
                <th class="py-1.5 text-right font-semibold text-text-muted">When</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border/50">
              {#each recentRequests as r, i (i)}
                {@const ok = !r.status || r.status === "ok" || r.status === "success"}
                <tr class="hover:bg-surface-2 transition-colors">
                  <td class="py-1.5">
                    <span class={`block w-1.5 h-1.5 rounded-full ${ok ? "bg-success" : "bg-error"}`}></span>
                  </td>
                  <td class="py-1.5 font-mono truncate max-w-[120px]" title={r.model}>{r.model}</td>
                  <td class="py-1.5 text-right whitespace-nowrap">
                    <span class="text-primary">{fmt(r.promptTokens)}↑</span>
                    {" "}
                    <span class="text-success">{fmt(r.completionTokens)}↓</span>
                  </td>
                  <td class="py-1.5 text-right text-text-muted whitespace-nowrap">{timeAgo(r.timestamp, clockTick)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </Card>
  </div>
{/snippet}

{#snippet renderSummaryCells(group)}
  {#if activeTableConfig?.mode === "model"}
    <td class="px-3 py-2.5 text-text-muted">—</td>
    <td class="px-3 py-2.5 text-right">{fmt(group.summary.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(group.summary.lastUsed)}</td>
  {:else}
    <td class="px-3 py-2.5 text-text-muted">—</td>
    <td class="px-3 py-2.5 text-text-muted">—</td>
    <td class="px-3 py-2.5 text-right">{fmt(group.summary.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(group.summary.lastUsed)}</td>
  {/if}
{/snippet}

{#snippet renderDetailCells(item)}
  {#if activeTableConfig?.mode === "model"}
    <td title={item.rawModel} class={`px-3 py-2.5 font-medium transition-colors ${item.pending > 0 ? "text-primary" : ""}`}>{item.rawModel}</td>
    <td class="px-3 py-2.5"><Badge variant={item.pending > 0 ? "primary" : "neutral"} size="sm">{item.provider}</Badge></td>
    <td class="px-3 py-2.5 text-right">{fmt(item.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(item.lastUsed)}</td>
  {:else if activeTableConfig?.mode === "account"}
    <td title={item.accountName || `Account ${item.connectionId?.slice(0, 8)}...`} class={`px-3 py-2.5 font-medium transition-colors ${item.pending > 0 ? "text-primary" : ""}`}>{item.accountName || `Account ${item.connectionId?.slice(0, 8)}...`}</td>
    <td title={item.rawModel} class={`px-3 py-2.5 font-medium transition-colors ${item.pending > 0 ? "text-primary" : ""}`}>{item.rawModel}</td>
    <td class="px-3 py-2.5"><Badge variant={item.pending > 0 ? "primary" : "neutral"} size="sm">{item.provider}</Badge></td>
    <td class="px-3 py-2.5 text-right">{fmt(item.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(item.lastUsed)}</td>
  {:else if activeTableConfig?.mode === "apiKey"}
    <td title={item.apiKeyMasked || item.keyName} class="px-3 py-2.5 font-medium font-mono text-xs">{item.apiKeyMasked || item.keyName}</td>
    <td title={item.rawModel} class="px-3 py-2.5">{item.rawModel}</td>
    <td class="px-3 py-2.5"><Badge variant="neutral" size="sm">{item.provider}</Badge></td>
    <td class="px-3 py-2.5 text-right">{fmt(item.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(item.lastUsed)}</td>
  {:else}
    <td title={item.endpoint} class="px-3 py-2.5 font-medium font-mono text-sm">{item.endpoint}</td>
    <td title={item.rawModel} class="px-3 py-2.5">{item.rawModel}</td>
    <td class="px-3 py-2.5"><Badge variant="neutral" size="sm">{item.provider}</Badge></td>
    <td class="px-3 py-2.5 text-right">{fmt(item.requests)}</td>
    <td class="px-3 py-2.5 text-right text-text-muted whitespace-nowrap">{fmtTime(item.lastUsed)}</td>
  {/if}
{/snippet}

{#if loading && !stats}
  <UsageStatsSkeleton />
{:else if !stats && !loading}
  <div class="flex min-w-0 flex-col gap-6">
    <div class="text-text-muted">Failed to load usage statistics.</div>
    {@render livePanel()}
  </div>
{:else}
  <div class="flex min-w-0 flex-col gap-6">
    {#if !hidePeriodSelector}
      <div class="flex w-full items-center gap-2 sm:w-auto sm:self-end">
        <div class="grid flex-1 grid-cols-6 items-center gap-1 rounded-full lg-inset p-1 sm:flex sm:flex-none">
          {#each PERIODS as p (p.value)}
            <button
              type="button"
              onclick={() => setPeriod(p.value)}
              disabled={fetching}
              class={`rounded-full px-3 py-1 text-sm font-medium transition-colors ${period === p.value ? "bg-[#e56a4a] text-white shadow-sm" : "text-text-muted hover:bg-surface-2 hover:text-text-main"}`}
            >
              {p.label}
            </button>
          {/each}
        </div>
        {#if fetching}
          <span class="material-symbols-outlined text-[16px] text-text-muted animate-spin">progress_activity</span>
        {/if}
      </div>
    {/if}

    {#if loading}
      {@render spinner()}
    {:else}
      <OverviewCards {stats} />
    {/if}

    {#if loading && !providers.length}
      {@render spinner()}
    {:else}
      {@render livePanel()}
    {/if}

    {#if loading}
      {@render spinner()}
    {:else if UsageChartComp}
      <UsageChartComp {period} />
    {:else}
      {@render usageChartSkeleton()}
    {/if}

    {#if !loading && (stats.byProvider || stats.byModel)}
      <div class="grid min-w-0 grid-cols-1 gap-2 lg:grid-cols-2">
        {#if ProviderBarChartComp}
          <ProviderBarChartComp byProvider={stats.byProvider} />
        {:else}
          {@render breakdownChartSkeleton()}
        {/if}
        {#if TopModelsChartComp}
          <TopModelsChartComp byModel={stats.byModel} />
        {:else}
          {@render breakdownChartSkeleton()}
        {/if}
      </div>
    {/if}

    <div class="flex flex-col gap-3">
      <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <select
          value={tableView}
          onchange={(e) => (tableView = e.currentTarget.value)}
          class="h-9 w-full cursor-pointer rounded-full px-3 text-sm font-medium text-text-main lg-inset outline-none transition-colors hover:bg-black/5 focus:ring-2 focus:ring-primary/30 dark:hover:bg-white/10 sm:w-auto"
        >
          {#each TABLE_OPTIONS as opt (opt.value)}
            <option value={opt.value}>{opt.label}</option>
          {/each}
        </select>
        <div class="grid grid-cols-2 items-center gap-1 rounded-full lg-inset p-1 sm:flex">
          <button
            type="button"
            onclick={() => (viewMode = "costs")}
            class={`px-3 py-1 rounded-full text-sm font-medium transition-colors ${viewMode === "costs" ? "bg-primary text-white shadow-sm" : "text-text-muted hover:text-text-main hover:bg-surface-2"}`}
          >
            Costs
          </button>
          <button
            type="button"
            onclick={() => (viewMode = "tokens")}
            class={`px-3 py-1 rounded-full text-sm font-medium transition-colors ${viewMode === "tokens" ? "bg-primary text-white shadow-sm" : "text-text-muted hover:text-text-main hover:bg-surface-2"}`}
          >
            Tokens
          </button>
        </div>
      </div>

      {#if loading}
        {@render spinner()}
      {:else if activeTableConfig}
        <UsageTable
          title=""
          columns={activeTableConfig.columns}
          groupedData={activeTableConfig.groupedData}
          tableType={tableView}
          {sortBy}
          {sortOrder}
          onToggleSort={toggleSort}
          {viewMode}
          storageKey={activeTableConfig.storageKey}
          {renderSummaryCells}
          {renderDetailCells}
          emptyMessage={activeTableConfig.emptyMessage}
        />
      {/if}
    </div>
  </div>
{/if}
