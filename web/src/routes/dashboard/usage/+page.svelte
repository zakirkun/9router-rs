<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact, formatNumber, formatTimestamp, formatUsd } from '$lib/api';
  import type { UsageRecord } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = $state(true);
  let period = $state('7d');
  let limit = $state(200);
  let records = $state<UsageRecord[]>([]);
  let stats = $state<import('$lib/types').UsageStats | null>(null);
  let search = $state('');

  async function load() {
    loading = true;
    try {
      const [hRes, sRes] = await Promise.all([
        api.usageHistory(limit),
        api.usageStats(period).catch(() => null)
      ]);
      records = hRes.history || [];
      stats = sRes;
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to fetch usage history');
    } finally {
      loading = false;
    }
  }

  onMount(load);

  let filtered = $derived(
    records.filter((r) => {
      const q = search.trim().toLowerCase();
      if (!q) return true;
      return (
        (r.provider || '').toLowerCase().includes(q) ||
        (r.model || '').toLowerCase().includes(q) ||
        (r.endpoint || '').toLowerCase().includes(q) ||
        (r.status || '').toLowerCase().includes(q)
      );
    })
  );

  let totals = $derived.by(() => {
    let prompt = 0;
    let completion = 0;
    let cost = 0;
    for (const r of filtered) {
      prompt += r.promptTokens || 0;
      completion += r.completionTokens || 0;
      cost += r.cost || 0;
    }
    return {
      requests: filtered.length,
      prompt,
      completion,
      totalTokens: prompt + completion,
      cost
    };
  });

  let byProvider = $derived.by(() => {
    const map = new Map<string, { requests: number; tokens: number; cost: number }>();
    for (const r of filtered) {
      const key = r.provider || 'unknown';
      const cur = map.get(key) || { requests: 0, tokens: 0, cost: 0 };
      cur.requests += 1;
      cur.tokens += (r.promptTokens || 0) + (r.completionTokens || 0);
      cur.cost += r.cost || 0;
      map.set(key, cur);
    }
    return Array.from(map.entries()).sort((a, b) => b[1].tokens - a[1].tokens);
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Usage History</h1>
      <p class="mt-0.5 text-sm text-muted">
        Token throughput, estimated cost, and per-provider request telemetry from SQLite.
      </p>
    </div>

    <div class="flex items-center gap-2">
      <select
        bind:value={period}
        onchange={load}
        aria-label="Stats period"
        class="rounded-md border border-border bg-panel px-2.5 py-1.5 text-xs text-ink"
      >
        <option value="today">Today</option>
        <option value="24h">Last 24h</option>
        <option value="7d">Last 7d</option>
        <option value="30d">Last 30d</option>
        <option value="all">All time</option>
      </select>
      <select
        bind:value={limit}
        onchange={load}
        aria-label="History window"
        class="rounded-md border border-border bg-panel px-2.5 py-1.5 text-xs text-ink"
      >
        <option value={100}>Last 100</option>
        <option value={200}>Last 200</option>
        <option value={500}>Last 500</option>
        <option value={1000}>Last 1,000</option>
      </select>
      <button
        type="button"
        onclick={load}
        disabled={loading}
        class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel px-3 py-1.5 text-xs font-medium text-muted hover:border-border-strong hover:text-ink disabled:opacity-50"
      >
        <Icon name="refresh" size={14} />
        <span>Refresh</span>
      </button>
    </div>
  </div>

  <!-- Summary KPIs -->
  <div class="grid grid-cols-2 gap-3 lg:grid-cols-4">
    <div class="rounded-lg border border-border bg-panel p-4">
      <div class="text-xs font-medium text-muted">Requests ({period})</div>
      <div class="mt-1.5 text-2xl font-semibold text-ink tabular-nums">
        {formatNumber(stats ? stats.totalRequests : totals.requests)}
      </div>
      {#if stats}
        <div class="mt-0.5 font-mono text-[11px] text-subtle tabular-nums">
          {formatNumber(stats.totalRequestsLifetime)} lifetime
        </div>
      {/if}
    </div>
    <div class="rounded-lg border border-border bg-panel p-4">
      <div class="text-xs font-medium text-muted">Prompt Tokens</div>
      <div class="mt-1.5 text-2xl font-semibold text-ink tabular-nums">
        {formatCompact(stats ? stats.totalPromptTokens : totals.prompt)}
      </div>
    </div>
    <div class="rounded-lg border border-border bg-panel p-4">
      <div class="text-xs font-medium text-muted">Completion Tokens</div>
      <div class="mt-1.5 text-2xl font-semibold text-ink tabular-nums">
        {formatCompact(stats ? stats.totalCompletionTokens : totals.completion)}
      </div>
    </div>
    <div class="rounded-lg border border-border bg-panel p-4">
      <div class="text-xs font-medium text-muted">Estimated Cost</div>
      <div class="mt-1.5 font-mono text-2xl font-semibold text-ink tabular-nums">
        {formatUsd(stats ? stats.totalCost : totals.cost)}
      </div>
    </div>
  </div>

  <!-- Provider breakdown -->
  {#if byProvider.length > 0}
    <section class="overflow-hidden rounded-lg border border-border bg-panel">
      <div class="border-b border-border px-4 py-2.5 text-xs font-semibold text-ink">
        Breakdown by Provider
      </div>
      <div class="divide-y divide-border">
        {#each byProvider as [provider, stats] (provider)}
          {@const share = totals.totalTokens > 0 ? Math.round((stats.tokens / totals.totalTokens) * 100) : 0}
          <div class="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5 text-xs">
            <div class="flex min-w-44 items-center gap-2.5">
              <span class="font-mono font-medium text-ink">{provider}</span>
              <span class="font-mono text-subtle tabular-nums">{stats.requests} reqs</span>
            </div>
            <div class="flex flex-1 items-center gap-3">
              <div class="h-1.5 flex-1 overflow-hidden rounded-full bg-elevated">
                <div class="h-full rounded-full bg-accent" style:width={`${share}%`}></div>
              </div>
              <span class="w-10 text-right font-mono text-subtle tabular-nums">{share}%</span>
            </div>
            <div class="flex items-center gap-4 font-mono text-muted tabular-nums">
              <span>{formatCompact(stats.tokens)} tok</span>
              <span class="w-16 text-right">{formatUsd(stats.cost)}</span>
            </div>
          </div>
        {/each}
      </div>
    </section>
  {/if}

  <!-- Log table -->
  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">Request Log</h2>
      <div class="relative">
        <span class="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-subtle">
          <Icon name="search" size={13} />
        </span>
        <input
          type="search"
          bind:value={search}
          placeholder="Search provider, model, status…"
          class="w-64 rounded-md border border-border bg-canvas py-1.5 pr-2.5 pl-8 text-xs text-ink placeholder:text-subtle"
        />
      </div>
    </div>

    {#if loading}
      <div class="space-y-2 p-4">
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
      </div>
    {:else if filtered.length === 0}
      <div class="px-4 py-10 text-center text-xs text-muted">
        {records.length === 0 ? 'No usage records recorded yet.' : 'No matching records.'}
      </div>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-border bg-elevated/60 text-subtle">
            <tr>
              <th class="px-4 py-2 font-medium">Timestamp</th>
              <th class="px-4 py-2 font-medium">Provider</th>
              <th class="px-4 py-2 font-medium">Model</th>
              <th class="px-4 py-2 font-medium">Endpoint</th>
              <th class="px-4 py-2 text-right font-medium">Prompt</th>
              <th class="px-4 py-2 text-right font-medium">Completion</th>
              <th class="px-4 py-2 text-right font-medium">Cost</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each filtered as row, i (`${row.timestamp}-${i}`)}
              <tr class="hover:bg-elevated/40">
                <td class="px-4 py-2 whitespace-nowrap text-muted tabular-nums">
                  {formatTimestamp(row.timestamp)}
                </td>
                <td class="px-4 py-2 font-mono text-ink">{row.provider || '—'}</td>
                <td class="px-4 py-2 font-mono text-ink">{row.model || '—'}</td>
                <td class="px-4 py-2 font-mono text-subtle">{row.endpoint || '—'}</td>
                <td class="px-4 py-2 text-right font-mono text-muted tabular-nums">
                  {formatNumber(row.promptTokens || 0)}
                </td>
                <td class="px-4 py-2 text-right font-mono text-muted tabular-nums">
                  {formatNumber(row.completionTokens || 0)}
                </td>
                <td class="px-4 py-2 text-right font-mono text-muted tabular-nums">
                  {formatUsd(row.cost || 0)}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</div>
