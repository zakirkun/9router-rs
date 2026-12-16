<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact, formatNumber, formatTimestamp, formatUsd } from '$lib/api';
  import type { ApiKeyItem, Combo, ProviderConnection, UsageRecord } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = $state(true);
  let providers = $state<ProviderConnection[]>([]);
  let combos = $state<Combo[]>([]);
  let keys = $state<ApiKeyItem[]>([]);
  let usage = $state<UsageRecord[]>([]);
  let origin = $state('');
  let copiedEndpoint = $state<string | null>(null);

  const endpoints = [
    { label: 'OpenAI Chat', path: '/v1/chat/completions', protocol: 'OpenAI' },
    { label: 'Anthropic Messages', path: '/v1/messages', protocol: 'Claude' },
    { label: 'OpenAI Responses', path: '/v1/responses', protocol: 'Responses' },
    { label: 'Gemini Native', path: '/v1beta/models/{model}:generateContent', protocol: 'Gemini' },
    { label: 'Embeddings', path: '/v1/embeddings', protocol: 'OpenAI' },
    { label: 'Model Catalog', path: '/v1/models', protocol: 'GET' }
  ];

  async function load() {
    loading = true;
    try {
      const [pRes, cRes, kRes, uRes] = await Promise.all([
        api.listProviders(),
        api.listCombos(),
        api.listKeys(),
        api.usageHistory(50)
      ]);
      providers = pRes.connections;
      combos = cRes.combos;
      keys = kRes.keys;
      usage = uRes.history;
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load overview data');
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    origin = window.location.origin;
    load();
  });

  let activeProviders = $derived(providers.filter((p) => p.isActive).length);
  let activeKeys = $derived(keys.filter((k) => k.isActive).length);
  let totalTokens = $derived(
    usage.reduce((sum, r) => sum + (r.promptTokens || 0) + (r.completionTokens || 0), 0)
  );
  let totalCost = $derived(usage.reduce((sum, r) => sum + (r.cost || 0), 0));

  async function copyText(text: string, id: string) {
    try {
      await navigator.clipboard.writeText(text);
      copiedEndpoint = id;
      toasts.success('Copied to clipboard');
      setTimeout(() => {
        if (copiedEndpoint === id) copiedEndpoint = null;
      }, 1500);
    } catch {
      toasts.error('Clipboard write blocked');
    }
  }
</script>

<div class="space-y-6">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Gateway Overview</h1>
      <p class="mt-0.5 text-sm text-muted">
        Multi-provider translation proxy for OpenAI, Claude, Gemini, Responses, and Ollama clients.
      </p>
    </div>
    <button
      type="button"
      onclick={load}
      disabled={loading}
      class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel px-3 py-1.5 text-xs font-medium text-muted transition-colors hover:border-border-strong hover:text-ink disabled:opacity-50"
    >
      <Icon name="refresh" size={14} />
      <span>Refresh</span>
    </button>
  </div>

  <!-- KPI strip -->
  <div class="grid grid-cols-2 gap-3 lg:grid-cols-4">
    <a
      href="/dashboard/providers"
      class="rounded-lg border border-border bg-panel p-4 transition-colors hover:border-border-strong"
    >
      <div class="flex items-center justify-between text-xs font-medium text-muted">
        <span>Active Providers</span>
        <Icon name="server" size={14} class="text-subtle" />
      </div>
      {#if loading}
        <div class="mt-2 h-7 w-16 animate-pulse rounded bg-elevated"></div>
      {:else}
        <div class="mt-2 text-2xl font-semibold tracking-tight text-ink tabular-nums">
          {activeProviders}
          <span class="text-sm font-normal text-subtle">/ {providers.length}</span>
        </div>
      {/if}
    </a>

    <a
      href="/dashboard/combos"
      class="rounded-lg border border-border bg-panel p-4 transition-colors hover:border-border-strong"
    >
      <div class="flex items-center justify-between text-xs font-medium text-muted">
        <span>Model Combos</span>
        <Icon name="layers" size={14} class="text-subtle" />
      </div>
      {#if loading}
        <div class="mt-2 h-7 w-12 animate-pulse rounded bg-elevated"></div>
      {:else}
        <div class="mt-2 text-2xl font-semibold tracking-tight text-ink tabular-nums">
          {combos.length}
        </div>
      {/if}
    </a>

    <a
      href="/dashboard/keys"
      class="rounded-lg border border-border bg-panel p-4 transition-colors hover:border-border-strong"
    >
      <div class="flex items-center justify-between text-xs font-medium text-muted">
        <span>Active API Keys</span>
        <Icon name="key" size={14} class="text-subtle" />
      </div>
      {#if loading}
        <div class="mt-2 h-7 w-16 animate-pulse rounded bg-elevated"></div>
      {:else}
        <div class="mt-2 text-2xl font-semibold tracking-tight text-ink tabular-nums">
          {activeKeys}
          <span class="text-sm font-normal text-subtle">/ {keys.length}</span>
        </div>
      {/if}
    </a>

    <a
      href="/dashboard/usage"
      class="rounded-lg border border-border bg-panel p-4 transition-colors hover:border-border-strong"
    >
      <div class="flex items-center justify-between text-xs font-medium text-muted">
        <span>Recent Tokens (50 reqs)</span>
        <Icon name="activity" size={14} class="text-subtle" />
      </div>
      {#if loading}
        <div class="mt-2 h-7 w-24 animate-pulse rounded bg-elevated"></div>
      {:else}
        <div class="mt-2 flex items-baseline gap-2">
          <span class="text-2xl font-semibold tracking-tight text-ink tabular-nums">
            {formatCompact(totalTokens)}
          </span>
          <span class="font-mono text-xs text-subtle tabular-nums">{formatUsd(totalCost)}</span>
        </div>
      {/if}
    </a>
  </div>

  <!-- Endpoints table -->
  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    <div class="flex items-center justify-between border-b border-border px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">Gateway Endpoints</h2>
      <span class="font-mono text-xs text-subtle">{origin || 'http://127.0.0.1:20128'}</span>
    </div>
    <div class="divide-y divide-border">
      {#each endpoints as ep (ep.path)}
        {@const fullUrl = `${origin}${ep.path}`}
        <div class="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-sm">
          <div class="flex items-center gap-3">
            <span class="w-20 shrink-0 rounded bg-elevated px-2 py-0.5 text-center font-mono text-[11px] font-medium text-muted">
              {ep.protocol}
            </span>
            <span class="font-medium text-ink">{ep.label}</span>
          </div>
          <div class="flex items-center gap-2">
            <code class="font-mono text-xs text-muted">{ep.path}</code>
            <button
              type="button"
              onclick={() => copyText(fullUrl, ep.path)}
              class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-subtle transition-colors hover:border-border-strong hover:text-ink"
              aria-label={`Copy ${ep.label} URL`}
            >
              <Icon name={copiedEndpoint === ep.path ? 'check' : 'copy'} size={13} />
            </button>
          </div>
        </div>
      {/each}
    </div>
  </section>

  <!-- Recent requests -->
  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    <div class="flex items-center justify-between border-b border-border px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">Recent Requests</h2>
      <a href="/dashboard/usage" class="text-xs font-medium text-accent hover:underline">
        View all
      </a>
    </div>
    {#if loading}
      <div class="space-y-2 p-4">
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
      </div>
    {:else if usage.length === 0}
      <div class="px-4 py-8 text-center">
        <p class="text-sm text-muted">No requests logged yet.</p>
        <p class="mt-1 text-xs text-subtle">
          Add a provider connection and send a request to <code class="font-mono">/v1/chat/completions</code>.
        </p>
        {#if providers.length === 0}
          <a
            href="/dashboard/providers"
            class="mt-3 inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
          >
            <Icon name="plus" size={13} />
            <span>Add first provider</span>
          </a>
        {/if}
      </div>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-border bg-elevated/60 text-subtle">
            <tr>
              <th class="px-4 py-2 font-medium">Time</th>
              <th class="px-4 py-2 font-medium">Provider</th>
              <th class="px-4 py-2 font-medium">Model</th>
              <th class="px-4 py-2 text-right font-medium">Prompt</th>
              <th class="px-4 py-2 text-right font-medium">Completion</th>
              <th class="px-4 py-2 text-right font-medium">Cost</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each usage.slice(0, 10) as row, i (`${row.timestamp}-${i}`)}
              <tr class="hover:bg-elevated/40">
                <td class="px-4 py-2 whitespace-nowrap text-muted tabular-nums">
                  {formatTimestamp(row.timestamp)}
                </td>
                <td class="px-4 py-2 font-mono text-ink">{row.provider || '—'}</td>
                <td class="px-4 py-2 font-mono text-ink">{row.model || '—'}</td>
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
