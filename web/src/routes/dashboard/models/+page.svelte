<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact } from '$lib/api';
  import type { ModelCatalogItem } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = $state(true);
  let models = $state<ModelCatalogItem[]>([]);
  let aliases = $state<Record<string, string>>({});
  let unavailable = $state<
    {
      provider: string;
      model: string;
      status: string;
      until?: string | null;
      connectionId: string;
      connectionName: string;
      lastError?: string | null;
    }[]
  >([]);
  let testingModelId = $state<string | null>(null);
  let query = $state('');
  let ownerFilter = $state('all');

  let newAlias = $state('');
  let newTarget = $state('');
  let savingAlias = $state(false);

  async function load() {
    loading = true;
    try {
      const [mRes, aRes, availRes] = await Promise.all([
        api.listModels(),
        api.listAliases(),
        api.getAvailability().catch(() => ({ models: [], unavailableCount: 0 }))
      ]);
      models = mRes.data || [];
      aliases = aRes.aliases || {};
      unavailable = availRes.models || [];
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load models');
    } finally {
      loading = false;
    }
  }

  async function clearModelCooldown(provider: string, model: string, connectionId: string) {
    try {
      await api.clearCooldown({ provider, model, connectionId });
      toasts.success(`Cooldown cleared for ${provider}/${model}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to clear cooldown');
    }
  }

  async function pingModel(id: string) {
    if (testingModelId) return;
    testingModelId = id;
    try {
      const res = await api.testModel(id);
      if (res.ok) {
        toasts.success(`${id} responded in ${res.latencyMs}ms`);
      } else {
        toasts.error(`${id} failed (${res.status}): ${res.error || 'Error'}`);
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Model test failed');
    } finally {
      testingModelId = null;
    }
  }

  onMount(load);

  let owners = $derived(
    Array.from(new Set(models.map((m) => m.owned_by || 'unknown'))).sort()
  );

  let filteredModels = $derived(
    models.filter((m) => {
      if (ownerFilter !== 'all' && (m.owned_by || 'unknown') !== ownerFilter) return false;
      const q = query.trim().toLowerCase();
      if (!q) return true;
      return (
        m.id.toLowerCase().includes(q) || (m.owned_by || '').toLowerCase().includes(q)
      );
    })
  );

  let aliasEntries = $derived(
    Object.entries(aliases).sort(([a], [b]) => a.localeCompare(b))
  );

  async function saveAlias(e: SubmitEvent) {
    e.preventDefault();
    if (savingAlias) return;
    const alias = newAlias.trim();
    const model = newTarget.trim();
    if (!alias || !model) return;
    savingAlias = true;
    try {
      await api.setAlias(alias, model);
      aliases = { ...aliases, [alias]: model };
      newAlias = '';
      newTarget = '';
      toasts.success(`Alias "${alias}" saved`);
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save alias');
    } finally {
      savingAlias = false;
    }
  }

  async function removeAlias(alias: string) {
    try {
      await api.deleteAlias(alias);
      const next = { ...aliases };
      delete next[alias];
      aliases = next;
      toasts.success(`Alias "${alias}" removed`);
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete alias');
    }
  }

  async function copyId(id: string) {
    try {
      await navigator.clipboard.writeText(id);
      toasts.success(`Copied "${id}"`);
    } catch {
      toasts.error('Clipboard write blocked');
    }
  }

  function capabilityTags(caps?: Record<string, unknown>): string[] {
    if (!caps) return [];
    return Object.entries(caps)
      .filter(([, v]) => v === true)
      .map(([k]) => k);
  }
</script>

<div class="space-y-6">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Models & Aliases</h1>
      <p class="mt-0.5 text-sm text-muted">
        Active models exposed on <code class="font-mono">/v1/models</code> and custom model aliases.
      </p>
    </div>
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

  {#if unavailable.length > 0}
    <section class="overflow-hidden rounded-lg border border-warning/40 bg-warning/5">
      <div class="flex items-center justify-between border-b border-warning/30 px-4 py-2.5">
        <div class="flex items-center gap-2 text-xs font-semibold text-warning">
          <Icon name="alert" size={14} />
          <span>Active Cooldowns &amp; Unavailable Models ({unavailable.length})</span>
        </div>
      </div>
      <div class="divide-y divide-warning/20">
        {#each unavailable as item (`${item.connectionId}:${item.model}`)}
          <div class="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-xs">
            <div class="space-y-0.5">
              <div class="font-mono font-medium text-ink">
                {item.provider}/{item.model}
                <span class="ml-1.5 rounded bg-warning/15 px-1.5 py-0.5 text-[10px] text-warning">{item.status}</span>
              </div>
              <div class="text-[11px] text-muted">
                {item.connectionName}{item.lastError ? ` — ${item.lastError}` : ''}
              </div>
            </div>
            <button
              type="button"
              onclick={() => clearModelCooldown(item.provider, item.model, item.connectionId)}
              class="rounded-md border border-border bg-panel px-2.5 py-1 text-xs font-medium text-ink hover:border-border-strong"
            >
              Clear Cooldown
            </button>
          </div>
        {/each}
      </div>
    </section>
  {/if}

  <!-- Aliases Panel -->
  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    <div class="border-b border-border px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">Model Aliases</h2>
      <p class="mt-0.5 text-xs text-muted">
        Map short client-side names (e.g. <code class="font-mono">fast</code>) to a concrete <code class="font-mono">provider/model</code>.
      </p>
    </div>

    <form onsubmit={saveAlias} class="grid gap-2.5 border-b border-border bg-elevated/30 p-4 sm:grid-cols-[1fr_1.4fr_auto]">
      <input
        type="text"
        required
        bind:value={newAlias}
        placeholder="Alias name (e.g. smart)"
        class="rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
      />
      <input
        type="text"
        required
        list="alias-model-options"
        bind:value={newTarget}
        placeholder="Target model (e.g. anthropic/claude-sonnet-4-5)"
        class="rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
      />
      <datalist id="alias-model-options">
        {#each models as m (m.id)}
          <option value={m.id}></option>
        {/each}
      </datalist>
      <button
        type="submit"
        disabled={savingAlias}
        class="inline-flex items-center justify-center gap-1.5 rounded-md bg-accent px-3.5 py-2 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
      >
        <Icon name="plus" size={13} />
        <span>{savingAlias ? 'Saving…' : 'Set Alias'}</span>
      </button>
    </form>

    {#if aliasEntries.length === 0}
      <div class="px-4 py-5 text-center text-xs text-subtle">
        No custom aliases configured.
      </div>
    {:else}
      <div class="divide-y divide-border">
        {#each aliasEntries as [alias, target] (alias)}
          <div class="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-xs">
            <div class="flex items-center gap-2 font-mono">
              <span class="font-semibold text-ink">{alias}</span>
              <span class="text-subtle">→</span>
              <span class="text-muted">{target}</span>
            </div>
            <button
              type="button"
              onclick={() => removeAlias(alias)}
              class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
              aria-label={`Delete alias ${alias}`}
            >
              <Icon name="trash" size={13} />
            </button>
          </div>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Catalog -->
  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    <div class="flex flex-wrap items-center justify-between gap-3 border-b border-border px-4 py-3">
      <h2 class="text-sm font-semibold text-ink">
        Available Models
        <span class="ml-1.5 font-mono text-xs font-normal text-subtle tabular-nums">
          ({filteredModels.length})
        </span>
      </h2>

      <div class="flex flex-wrap items-center gap-2">
        <div class="relative">
          <span class="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-subtle">
            <Icon name="search" size={13} />
          </span>
          <input
            type="search"
            bind:value={query}
            placeholder="Filter models…"
            class="w-52 rounded-md border border-border bg-canvas py-1.5 pr-2.5 pl-8 text-xs text-ink placeholder:text-subtle"
          />
        </div>

        <select
          bind:value={ownerFilter}
          aria-label="Filter by provider"
          class="rounded-md border border-border bg-canvas px-2.5 py-1.5 text-xs text-ink"
        >
          <option value="all">All providers</option>
          {#each owners as owner (owner)}
            <option value={owner}>{owner}</option>
          {/each}
        </select>
      </div>
    </div>

    {#if loading}
      <div class="space-y-2 p-4">
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
        <div class="h-8 animate-pulse rounded bg-elevated"></div>
      </div>
    {:else if filteredModels.length === 0}
      <div class="px-4 py-10 text-center text-xs text-muted">
        {#if models.length === 0}
          No active models exposed yet. Add and enable a provider connection first.
        {:else}
          No models match "{query}".
        {/if}
      </div>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-border bg-elevated/60 text-subtle">
            <tr>
              <th class="px-4 py-2 font-medium">Model ID</th>
              <th class="px-4 py-2 font-medium">Owner</th>
              <th class="px-4 py-2 text-right font-medium">Context</th>
              <th class="px-4 py-2 text-right font-medium">Max Output</th>
              <th class="px-4 py-2 font-medium">Capabilities</th>
              <th class="px-4 py-2 text-right font-medium">Actions</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each filteredModels as m (m.id)}
              {@const caps = capabilityTags(m.capabilities)}
              <tr class="hover:bg-elevated/40">
                <td class="px-4 py-2.5 font-mono font-medium text-ink">{m.id}</td>
                <td class="px-4 py-2.5 font-mono text-muted">{m.owned_by || '—'}</td>
                <td class="px-4 py-2.5 text-right font-mono text-muted tabular-nums">
                  {m.context_length ? formatCompact(m.context_length) : '—'}
                </td>
                <td class="px-4 py-2.5 text-right font-mono text-muted tabular-nums">
                  {m.max_completion_tokens ? formatCompact(m.max_completion_tokens) : '—'}
                </td>
                <td class="px-4 py-2.5">
                  <div class="flex flex-wrap gap-1">
                    {#each caps.slice(0, 4) as cap (cap)}
                      <span class="rounded bg-elevated px-1.5 py-0.5 font-mono text-[10px] text-muted">
                        {cap}
                      </span>
                    {/each}
                  </div>
                </td>
                <td class="px-4 py-2.5 text-right">
                  <div class="inline-flex items-center gap-1">
                    <button
                      type="button"
                      onclick={() => pingModel(m.id)}
                      disabled={testingModelId === m.id}
                      class="rounded border border-border px-2 py-1 text-[11px] text-muted hover:border-border-strong hover:text-ink disabled:opacity-50"
                    >
                      {testingModelId === m.id ? 'Testing…' : 'Test'}
                    </button>
                    <button
                      type="button"
                      onclick={() => copyId(m.id)}
                      class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-subtle hover:border-border-strong hover:text-ink"
                      aria-label={`Copy ${m.id}`}
                    >
                      <Icon name="copy" size={13} />
                    </button>
                  </div>
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</div>
