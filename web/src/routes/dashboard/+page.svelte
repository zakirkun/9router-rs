<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact, formatNumber, formatTimestamp, formatUsd } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import UsageChart from '$lib/components/UsageChart.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type {
    ApiKeyItem,
    Combo,
    ProviderConnection,
    UsageChartDay,
    UsageRecord,
    UsageStats
  } from '$lib/types';

  let loading = $state(true);
  let clearingCooldowns = $state(false);
  let providers = $state<ProviderConnection[]>([]);
  let combos = $state<Combo[]>([]);
  let keys = $state<ApiKeyItem[]>([]);
  let usage = $state<UsageRecord[]>([]);
  let stats = $state<UsageStats | null>(null);
  let chart = $state<UsageChartDay[]>([]);
  let chartMetric = $state<'requests' | 'cost' | 'tokens'>('requests');
  let unavailableCount = $state(0);
  let origin = $state('http://localhost:20128');

  let activeProviders = $derived(providers.filter((p) => p.isActive).length);

  async function load() {
    loading = true;
    try {
      const [p, c, k, u, st, ch, av] = await Promise.all([
        api.listProviders(),
        api.listCombos(),
        api.listKeys(),
        api.usageHistory(10),
        api.usageStats('7d').catch(() => null),
        api.usageChart(14).catch(() => ({ chart: [] })),
        api.getAvailability().catch(() => ({ models: [], unavailableCount: 0 }))
      ]);
      providers = p.connections ?? [];
      combos = c.combos ?? [];
      keys = k.keys ?? [];
      usage = u.history ?? [];
      stats = st;
      chart = ch.chart ?? [];
      unavailableCount = av.unavailableCount ?? 0;
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load overview');
    } finally {
      loading = false;
    }
  }

  async function clearAllCooldowns() {
    clearingCooldowns = true;
    try {
      const res = await api.clearCooldown({});
      toasts.success(
        res.cleared > 0 ? `Cleared cooldowns on ${res.cleared} connection(s)` : 'All clear'
      );
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to clear cooldowns');
    } finally {
      clearingCooldowns = false;
    }
  }

  async function copy(text: string, label: string) {
    await navigator.clipboard.writeText(text);
    toasts.success(`Copied ${label}`);
  }

  onMount(() => {
    origin = window.location.origin;
    void load();
  });
</script>

<svelte:head>
  <title>Overview · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Gateway Overview</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Live provider posture, 14-day routing volume, and quick-copy client endpoints.
      </p>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <a href="/" class="btn btn-secondary btn-sm">
        <Icon name="radio" size={14} class="text-accent" />
        <span>Status Board</span>
      </a>
      <a href="/dashboard/translator" class="btn btn-secondary btn-sm">
        <Icon name="code" size={14} />
        <span>Translator</span>
      </a>
      <button type="button" class="btn btn-secondary btn-sm" disabled={loading} onclick={load}>
        <Icon name="refresh" size={14} class={loading ? 'animate-spin' : ''} />
        <span>Refresh</span>
      </button>
    </div>
  </div>

  {#if unavailableCount > 0}
    <div
      class="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-warning/35 bg-warning-soft px-4 py-3 text-sm"
    >
      <div class="flex items-center gap-2.5 text-ink">
        <Icon name="alert" size={16} class="shrink-0 text-warning" />
        <span>
          <strong class="font-semibold tnum">{unavailableCount}</strong> active cooldown or
          degraded provider lock{unavailableCount === 1 ? '' : 's'} detected.
        </span>
      </div>
      <div class="flex items-center gap-2">
        <a href="/dashboard/models" class="btn btn-secondary btn-sm">Inspect</a>
        <button
          type="button"
          class="btn btn-primary btn-sm"
          disabled={clearingCooldowns}
          onclick={clearAllCooldowns}
        >
          <Icon name="zap" size={13} />
          <span>{clearingCooldowns ? 'Clearing…' : 'Clear All'}</span>
        </button>
      </div>
    </div>
  {/if}

  <!-- Unified 4-metric KPI strip -->
  <section
    class="sheet grid grid-cols-2 divide-y divide-border sm:grid-cols-4 sm:divide-x sm:divide-y-0"
    aria-label="Gateway KPIs"
  >
    <div class="px-4 py-3.5">
      <div class="text-xs font-medium text-subtle">Provider Connections</div>
      <div class="mt-1 flex items-baseline gap-2 tnum">
        <span class="text-2xl font-semibold text-ink">
          {loading ? '—' : formatNumber(activeProviders)}
        </span>
        <span class="text-xs text-subtle">of {providers.length} active</span>
      </div>
    </div>

    <div class="px-4 py-3.5">
      <div class="text-xs font-medium text-subtle">Requests (7d)</div>
      <div class="mt-1 flex items-baseline gap-2 tnum">
        <span class="text-2xl font-semibold text-ink">
          {loading ? '—' : formatNumber(stats?.totalRequests ?? 0)}
        </span>
        <span class="text-xs text-subtle">
          {formatCompact(stats?.totalRequestsLifetime ?? 0)} lifetime
        </span>
      </div>
    </div>

    <div class="px-4 py-3.5">
      <div class="text-xs font-medium text-subtle">Estimated Spend (7d)</div>
      <div class="mt-1 flex items-baseline gap-2 tnum">
        <span class="text-2xl font-semibold text-accent">
          {loading ? '—' : formatUsd(stats?.totalCost ?? 0)}
        </span>
        <span class="text-xs text-subtle">
          {formatCompact(stats?.totalTokens ?? 0)} tok
        </span>
      </div>
    </div>

    <div class="px-4 py-3.5">
      <div class="text-xs font-medium text-subtle">Combos &amp; API Keys</div>
      <div class="mt-1 flex items-baseline gap-2 tnum">
        <span class="text-2xl font-semibold text-ink">
          {loading ? '—' : `${combos.length} / ${keys.length}`}
        </span>
        <span class="text-xs text-subtle">configured</span>
      </div>
    </div>
  </section>

  <!-- Chart + Endpoints row -->
  <section class="grid gap-5 lg:grid-cols-5">
    <div class="sheet p-4 lg:col-span-3">
      <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 class="text-sm font-semibold text-ink">14-Day Traffic &amp; Spend</h2>
          <p class="text-xs text-subtle">Daily gateway throughput across all providers</p>
        </div>
        <div class="inline-flex rounded-lg border border-border bg-panel-subtle p-0.5 text-xs">
          {#each [
            { id: 'requests', label: 'Requests' },
            { id: 'cost', label: 'Spend' },
            { id: 'tokens', label: 'Tokens' }
          ] as m}
            <button
              type="button"
              class="rounded-md px-2.5 py-1 font-medium transition-colors"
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
      <UsageChart data={chart} metric={chartMetric} height={180} />
    </div>

    <div class="sheet overflow-hidden lg:col-span-2">
      <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-3">
        <h2 class="text-sm font-semibold text-ink">Client Endpoints</h2>
        <a href="/dashboard/keys" class="text-xs font-medium text-accent hover:underline">
          API Keys
        </a>
      </div>
      <div class="divide-y divide-border">
        {#each [
          { label: 'OpenAI Chat', url: `${origin}/v1/chat/completions` },
          { label: 'Anthropic Messages', url: `${origin}/v1/messages` },
          { label: 'OpenAI Responses', url: `${origin}/v1/responses` },
          { label: 'Models Catalog', url: `${origin}/v1/models` }
        ] as ep}
          <div class="flex items-center justify-between gap-2 px-4 py-2.5">
            <div class="min-w-0">
              <div class="text-xs font-medium text-ink">{ep.label}</div>
              <code class="block truncate font-mono text-[11px] text-subtle">{ep.url}</code>
            </div>
            <button
              type="button"
              class="btn btn-secondary btn-sm shrink-0"
              onclick={() => copy(ep.url, ep.label)}
            >
              <Icon name="copy" size={12} />
            </button>
          </div>
        {/each}
      </div>
    </div>
  </section>

  <!-- Recent Requests -->
  <section class="sheet overflow-hidden">
    <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">Recent Requests</h2>
      <a href="/dashboard/usage" class="text-xs font-medium text-accent hover:underline">
        View full telemetry
      </a>
    </div>

    {#if usage.length === 0}
      <div class="px-6 py-10 text-center">
        <p class="text-sm font-medium text-ink">No requests logged yet</p>
        <p class="mt-1 text-xs text-subtle">
          Add a provider connection and send your first completion to see real-time telemetry here.
        </p>
        {#if providers.length === 0}
          <a href="/dashboard/providers" class="btn btn-primary btn-sm mt-4">
            <Icon name="plus" size={13} />
            <span>Add Provider Connection</span>
          </a>
        {/if}
      </div>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead>
            <tr
              class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase"
            >
              <th class="px-4 py-2.5">Time</th>
              <th class="px-3 py-2.5">Provider</th>
              <th class="px-3 py-2.5">Model</th>
              <th class="px-3 py-2.5 text-right">Tokens</th>
              <th class="px-3 py-2.5 text-right">Cost</th>
              <th class="px-4 py-2.5 text-right">Status</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each usage as row}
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
                <td class="px-3 py-2.5 font-mono text-ink-secondary">
                  <span class="inline-flex items-center gap-1.5">
                    {#if row.model}
                      <ProviderIcon
                        providerId={row.provider}
                        modelId={row.model}
                        label={row.model}
                        size={14}
                      />
                    {/if}
                    <span>{row.model ?? '—'}</span>
                  </span>
                </td>
                <td class="px-3 py-2.5 text-right font-mono text-ink-secondary tnum">
                  {formatCompact((row.promptTokens || 0) + (row.completionTokens || 0))}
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
</div>
