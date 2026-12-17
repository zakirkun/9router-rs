<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact, formatNumber, formatTimestamp, formatUsd } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import UsageChart from '$lib/components/UsageChart.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { RequestDetailRow, UsageChartDay, UsageRecord, UsageStats } from '$lib/types';

  let activeTab = $state<'telemetry' | 'details'>('telemetry');
  let loading = $state(true);
  let period = $state<'today' | '24h' | '7d' | '30d' | '60d' | 'all'>('7d');
  let chartDays = $state<7 | 14 | 30>(14);
  let chartMetric = $state<'requests' | 'cost' | 'tokens'>('requests');
  let history = $state<UsageRecord[]>([]);
  let stats = $state<UsageStats | null>(null);
  let chart = $state<UsageChartDay[]>([]);
  let search = $state('');

  // Observability request details
  let details = $state<RequestDetailRow[]>([]);
  let detailsPage = $state(1);
  let detailsTotalPages = $state(1);
  let detailsTotalItems = $state(0);
  let detailsLoading = $state(false);

  let providerRows = $derived.by(() => {
    const map = stats?.byProvider ?? {};
    const entries = Object.entries(map)
      .map(([name, d]) => ({
        name,
        requests: d.requests || 0,
        tokens: (d.promptTokens || 0) + (d.completionTokens || 0),
        cached: d.cachedTokens || 0,
        cost: d.cost || 0
      }))
      .sort((a, b) => b.cost - a.cost || b.requests - a.requests);
    const maxReq = Math.max(1, ...entries.map((e) => e.requests));
    return entries.map((e) => ({ ...e, pct: Math.max(4, Math.round((e.requests / maxReq) * 100)) }));
  });

  let filteredHistory = $derived.by(() => {
    const q = search.trim().toLowerCase();
    if (!q) return history;
    return history.filter(
      (r) =>
        (r.model ?? '').toLowerCase().includes(q) ||
        (r.provider ?? '').toLowerCase().includes(q) ||
        (r.endpoint ?? '').toLowerCase().includes(q)
    );
  });

  async function loadTelemetry() {
    loading = true;
    try {
      const [h, st, ch] = await Promise.all([
        api.usageHistory(200),
        api.usageStats(period),
        api.usageChart(chartDays)
      ]);
      history = h.history ?? [];
      stats = st;
      chart = ch.chart ?? [];
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load usage telemetry');
    } finally {
      loading = false;
    }
  }

  async function loadDetails(pageNum = 1) {
    detailsLoading = true;
    try {
      const res = await api.usageRequestDetails(pageNum, 25);
      details = res.details ?? [];
      detailsPage = res.pagination.page;
      detailsTotalPages = Math.max(1, res.pagination.totalPages);
      detailsTotalItems = res.pagination.totalItems;
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load request details');
    } finally {
      detailsLoading = false;
    }
  }

  async function selectPeriod(next: typeof period) {
    period = next;
    await loadTelemetry();
  }

  async function selectChartDays(days: 7 | 14 | 30) {
    chartDays = days;
    try {
      const ch = await api.usageChart(days);
      chart = ch.chart ?? [];
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load chart');
    }
  }

  function openTab(tab: 'telemetry' | 'details') {
    activeTab = tab;
    if (tab === 'details' && details.length === 0) {
      void loadDetails(1);
    }
  }

  onMount(() => {
    void loadTelemetry();
  });
</script>

<svelte:head>
  <title>Usage & Spend · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Usage &amp; Spend</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Daily request volume, token accounting, provider cost breakdown, and observability metadata.
      </p>
    </div>

    <div class="flex flex-wrap items-center gap-2">
      <div class="inline-flex rounded-lg border border-border bg-panel p-0.5 text-xs">
        <button
          type="button"
          class="rounded-md px-2.5 py-1 font-medium transition-colors"
          class:bg-accent={activeTab === 'telemetry'}
          class:text-accent-ink={activeTab === 'telemetry'}
          class:text-subtle={activeTab !== 'telemetry'}
          onclick={() => openTab('telemetry')}
        >
          Telemetry &amp; Charts
        </button>
        <button
          type="button"
          class="rounded-md px-2.5 py-1 font-medium transition-colors"
          class:bg-accent={activeTab === 'details'}
          class:text-accent-ink={activeTab === 'details'}
          class:text-subtle={activeTab !== 'details'}
          onclick={() => openTab('details')}
        >
          Request Details
        </button>
      </div>

      <button
        type="button"
        class="btn btn-secondary btn-sm"
        disabled={loading || detailsLoading}
        onclick={() => (activeTab === 'telemetry' ? loadTelemetry() : loadDetails(detailsPage))}
      >
        <Icon name="refresh" size={14} class={loading || detailsLoading ? 'animate-spin' : ''} />
        <span>Refresh</span>
      </button>
    </div>
  </div>

  {#if activeTab === 'telemetry'}
    <!-- Period selector strip -->
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div class="inline-flex flex-wrap rounded-lg border border-border bg-panel p-0.5 text-xs">
        {#each [
          { id: 'today', label: 'Today' },
          { id: '24h', label: '24h' },
          { id: '7d', label: '7d' },
          { id: '30d', label: '30d' },
          { id: '60d', label: '60d' },
          { id: 'all', label: 'All Time' }
        ] as p}
          <button
            type="button"
            class="rounded-md px-2.5 py-1 font-medium transition-colors"
            class:bg-accent={period === p.id}
            class:text-accent-ink={period === p.id}
            class:text-subtle={period !== p.id}
            class:hover:text-ink={period !== p.id}
            onclick={() => selectPeriod(p.id as typeof period)}
          >
            {p.label}
          </button>
        {/each}
      </div>
      <span class="font-mono text-xs text-subtle tnum">
        Lifetime requests: <strong class="text-ink">{formatNumber(stats?.totalRequestsLifetime ?? 0)}</strong>
      </span>
    </div>

    <!-- Unified KPI strip -->
    <section
      class="sheet grid grid-cols-2 divide-y divide-border sm:grid-cols-4 sm:divide-x sm:divide-y-0"
    >
      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Requests ({period})</div>
        <div class="mt-1 text-2xl font-semibold text-ink tnum">
          {loading ? '—' : formatNumber(stats?.totalRequests ?? 0)}
        </div>
      </div>
      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Prompt / Completion</div>
        <div class="mt-1 flex items-baseline gap-1.5 tnum">
          <span class="text-2xl font-semibold text-ink">
            {loading ? '—' : formatCompact(stats?.totalTokens ?? 0)}
          </span>
          <span class="font-mono text-xs text-subtle">
            ({formatCompact(stats?.totalPromptTokens ?? 0)} / {formatCompact(stats?.totalCompletionTokens ?? 0)})
          </span>
        </div>
      </div>
      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Cached Tokens</div>
        <div class="mt-1 text-2xl font-semibold text-success tnum">
          {loading ? '—' : formatCompact(stats?.totalCachedTokens ?? 0)}
        </div>
      </div>
      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Estimated Spend</div>
        <div class="mt-1 text-2xl font-semibold text-accent tnum">
          {loading ? '—' : formatUsd(stats?.totalCost ?? 0)}
        </div>
      </div>
    </section>

    <!-- Chart + Provider Breakdown -->
    <section class="grid gap-5 lg:grid-cols-5">
      <div class="sheet p-4 lg:col-span-3">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div>
            <h2 class="text-sm font-semibold text-ink">Daily Activity</h2>
            <p class="text-xs text-subtle">Aggregated from SQLite daily rollups</p>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <div class="inline-flex rounded-lg border border-border bg-panel-subtle p-0.5 text-xs">
              {#each [7, 14, 30] as d}
                <button
                  type="button"
                  class="rounded-md px-2 py-0.5 font-mono font-medium transition-colors"
                  class:bg-panel={chartDays === d}
                  class:text-ink={chartDays === d}
                  class:text-subtle={chartDays !== d}
                  onclick={() => selectChartDays(d as 7 | 14 | 30)}
                >
                  {d}d
                </button>
              {/each}
            </div>
            <div class="inline-flex rounded-lg border border-border bg-panel-subtle p-0.5 text-xs">
              {#each [
                { id: 'requests', label: 'Req' },
                { id: 'cost', label: 'USD' },
                { id: 'tokens', label: 'Tok' }
              ] as m}
                <button
                  type="button"
                  class="rounded-md px-2 py-0.5 font-medium transition-colors"
                  class:bg-panel={chartMetric === m.id}
                  class:text-ink={chartMetric === m.id}
                  class:text-subtle={chartMetric !== m.id}
                  onclick={() => (chartMetric = m.id as 'requests' | 'cost' | 'tokens')}
                >
                  {m.label}
                </button>
              {/each}
            </div>
          </div>
        </div>
        <UsageChart data={chart} metric={chartMetric} height={210} />
      </div>

      <div class="sheet flex flex-col overflow-hidden lg:col-span-2">
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Provider Breakdown ({period})</h2>
        </div>
        {#if providerRows.length === 0}
          <div class="flex flex-1 items-center justify-center p-6 text-xs text-subtle">
            No provider usage recorded in this period.
          </div>
        {:else}
          <div class="divide-y divide-border p-3">
            {#each providerRows as p (p.name)}
              <div class="py-2.5 first:pt-1 last:pb-1">
                <div class="flex items-center justify-between text-xs">
                  <span class="inline-flex items-center gap-2">
                    <ProviderIcon providerId={p.name} label={p.name} size={18} />
                    <span class="font-mono font-semibold text-ink">{p.name}</span>
                  </span>
                  <span class="font-mono text-accent tnum">{formatUsd(p.cost)}</span>
                </div>
                <div class="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-panel-subtle">
                  <div class="h-full rounded-full bg-accent" style="width: {p.pct}%;"></div>
                </div>
                <div class="mt-1 flex items-center justify-between font-mono text-[11px] text-subtle tnum">
                  <span>{formatNumber(p.requests)} req</span>
                  <span>{formatCompact(p.tokens)} tokens</span>
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>
    </section>

    <!-- Request History Table -->
    <section class="sheet overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-3 border-b border-border bg-rail/60 px-4 py-3">
        <h2 class="text-sm font-semibold text-ink">Request History (Latest 200)</h2>
        <div class="relative w-full sm:w-64">
          <Icon
            name="search"
            size={14}
            class="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-subtle"
          />
          <input
            bind:value={search}
            type="search"
            class="field py-1.5 pl-8 text-xs"
            placeholder="Filter model, provider, endpoint…"
          />
        </div>
      </div>

      {#if filteredHistory.length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">No matching request logs.</div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead>
              <tr
                class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase"
              >
                <th class="px-4 py-2.5">Timestamp</th>
                <th class="px-3 py-2.5">Provider</th>
                <th class="px-3 py-2.5">Model</th>
                <th class="hidden px-3 py-2.5 md:table-cell">Endpoint</th>
                <th class="px-3 py-2.5 text-right">Prompt / Comp</th>
                <th class="px-3 py-2.5 text-right">Cost</th>
                <th class="px-4 py-2.5 text-right">Status</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each filteredHistory as row}
                <tr class="hover:bg-panel-subtle/60">
                  <td class="px-4 py-2.5 whitespace-nowrap text-subtle tnum">
                    {formatTimestamp(row.timestamp)}
                  </td>
                  <td class="px-3 py-2.5 font-mono text-ink">
                    <span class="inline-flex items-center gap-1.5">
                      {#if row.provider}
                        <ProviderIcon providerId={row.provider} label={row.provider} size={16} />
                      {/if}
                      <span>{row.provider ?? '—'}</span>
                    </span>
                  </td>
                  <td class="px-3 py-2.5 font-mono text-ink-secondary">{row.model ?? '—'}</td>
                  <td class="hidden px-3 py-2.5 font-mono text-[11px] text-subtle md:table-cell">
                    {row.endpoint ?? '—'}
                  </td>
                  <td class="px-3 py-2.5 text-right font-mono text-ink-secondary tnum">
                    {formatCompact(row.promptTokens || 0)} / {formatCompact(row.completionTokens || 0)}
                  </td>
                  <td class="px-3 py-2.5 text-right font-mono text-ink tnum">
                    {formatUsd(row.cost || 0)}
                  </td>
                  <td class="px-4 py-2.5 text-right">
                    <StatusPill
                      status={row.status === 'error' ? 'degraded' : 'operational'}
                      label={row.status ?? 'ok'}
                    />
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {:else}
    <!-- Request Details Observability Tab -->
    <section class="sheet overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border bg-rail/60 px-4 py-3">
        <div>
          <h2 class="text-sm font-semibold text-ink">Request Observability Records</h2>
          <p class="text-xs text-subtle">
            Sanitized routing metadata captured when Observability is enabled in Settings (payload bodies are redacted).
          </p>
        </div>
        <span class="font-mono text-xs text-subtle tnum">{formatNumber(detailsTotalItems)} total</span>
      </div>

      {#if detailsLoading}
        <div class="px-6 py-10 text-center text-sm text-subtle">Loading request details…</div>
      {:else if details.length === 0}
        <div class="px-6 py-12 text-center">
          <p class="text-sm font-medium text-ink">No observability records stored</p>
          <p class="mt-1 text-xs text-subtle">
            Enable <strong class="text-ink">Observability</strong> in
            <a href="/dashboard/settings" class="text-accent hover:underline">Settings</a> to capture
            per-request routing latency and status metadata.
          </p>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead>
              <tr
                class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase"
              >
                <th class="px-4 py-2.5">Timestamp</th>
                <th class="px-3 py-2.5">Provider</th>
                <th class="px-3 py-2.5">Model</th>
                <th class="hidden px-3 py-2.5 md:table-cell">Record ID</th>
                <th class="px-4 py-2.5 text-right">Status</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each details as d (d.id)}
                <tr class="hover:bg-panel-subtle/60">
                  <td class="px-4 py-2.5 whitespace-nowrap text-subtle tnum">
                    {formatTimestamp(d.timestamp)}
                  </td>
                  <td class="px-3 py-2.5 font-mono text-ink">
                    <span class="inline-flex items-center gap-1.5">
                      {#if d.provider}
                        <ProviderIcon providerId={d.provider} label={d.provider} size={16} />
                      {/if}
                      <span>{d.provider ?? '—'}</span>
                    </span>
                  </td>
                  <td class="px-3 py-2.5 font-mono text-ink-secondary">{d.model ?? '—'}</td>
                  <td class="hidden max-w-xs truncate px-3 py-2.5 font-mono text-[11px] text-subtle md:table-cell">
                    {d.id}
                  </td>
                  <td class="px-4 py-2.5 text-right">
                    <StatusPill
                      status={d.status === 'error' ? 'degraded' : 'operational'}
                      label={d.status ?? 'ok'}
                    />
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>

        <div class="flex items-center justify-between border-t border-border bg-rail/40 px-4 py-2.5 text-xs">
          <span class="text-subtle tnum">Page {detailsPage} of {detailsTotalPages}</span>
          <div class="flex items-center gap-2">
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={detailsPage <= 1 || detailsLoading}
              onclick={() => loadDetails(detailsPage - 1)}
            >
              Previous
            </button>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={detailsPage >= detailsTotalPages || detailsLoading}
              onclick={() => loadDetails(detailsPage + 1)}
            >
              Next
            </button>
          </div>
        </div>
      {/if}
    </section>
  {/if}
</div>
