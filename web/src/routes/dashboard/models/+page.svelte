<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatContext, formatRemaining } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { CustomModelEntry, ModelCatalogItem } from '$lib/types';

  interface CooldownItem {
    provider: string;
    model: string;
    status: string;
    until?: string | null;
    remainingMs?: number | null;
    connectionId: string;
    connectionName: string;
    lastError?: string | null;
  }

  let activeTab = $state<'catalog' | 'aliases' | 'custom' | 'disabled'>('catalog');
  let loading = $state(true);
  let models = $state<ModelCatalogItem[]>([]);
  let aliases = $state<Record<string, string>>({});
  let customModels = $state<CustomModelEntry[]>([]);
  let disabledMap = $state<Record<string, string[]>>({});
  let cooldowns = $state<CooldownItem[]>([]);

  let search = $state('');
  let pingingId = $state<string | null>(null);
  let pingBadges = $state<Record<string, { ok: boolean; latencyMs: number; error?: string | null }>>({});

  // Alias form
  let newAlias = $state('');
  let newTarget = $state('');
  let savingAlias = $state(false);

  // Custom model form
  let cmAlias = $state('openai');
  let cmId = $state('');
  let cmUpstream = $state('');
  let savingCustom = $state(false);

  let filteredModels = $derived.by(() => {
    const q = search.trim().toLowerCase();
    if (!q) return models;
    return models.filter(
      (m) => m.id.toLowerCase().includes(q) || (m.owned_by ?? '').toLowerCase().includes(q)
    );
  });

  let disabledEntries = $derived.by(() => {
    const out: { providerAlias: string; modelId: string }[] = [];
    for (const [pa, list] of Object.entries(disabledMap)) {
      for (const id of list) {
        out.push({ providerAlias: pa, modelId: id });
      }
    }
    return out;
  });

  async function load() {
    loading = true;
    try {
      const [m, a, av, cm, dis] = await Promise.all([
        api.listModels(),
        api.listAliases(),
        api.getAvailability().catch(() => ({ models: [], unavailableCount: 0 })),
        api.listCustomModels().catch(() => ({ models: [] })),
        api.getDisabledModels().catch(() => ({ disabled: {} }))
      ]);
      models = m.data ?? [];
      aliases = a.aliases ?? {};
      cooldowns = av.models ?? [];
      customModels = cm.models ?? [];
      disabledMap = dis.disabled ?? {};
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load models');
    } finally {
      loading = false;
    }
  }

  async function clearCooldown(item?: CooldownItem) {
    try {
      const payload = item
        ? {
            provider: item.provider,
            model: item.model === '*' ? undefined : item.model,
            connectionId: item.connectionId
          }
        : {};
      const res = await api.clearCooldown(payload);
      toasts.success(
        res.cleared > 0 ? `Cleared cooldown on ${res.cleared} connection(s)` : 'Cooldowns cleared'
      );
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to clear cooldown');
    }
  }

  async function pingModel(modelId: string) {
    pingingId = modelId;
    try {
      const res = await api.testModel(modelId);
      pingBadges = { ...pingBadges, [modelId]: res };
      if (res.ok) {
        toasts.success(`${modelId} OK in ${res.latencyMs}ms`);
      } else {
        toasts.error(`${modelId}: ${res.error || `HTTP ${res.status}`}`);
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Ping failed');
    } finally {
      pingingId = null;
    }
  }

  async function disableModel(item: ModelCatalogItem) {
    const slash = item.id.indexOf('/');
    if (slash < 1) return;
    const providerAlias = item.id.slice(0, slash);
    const shortId = item.id.slice(slash + 1);
    try {
      await api.disableModels(providerAlias, [shortId]);
      toasts.info(`Disabled ${item.id}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to disable model');
    }
  }

  async function enableDisabled(providerAlias: string, id: string) {
    try {
      await api.enableModels(providerAlias, id);
      toasts.success(`Re-enabled ${providerAlias}/${id}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to enable model');
    }
  }

  async function addAlias(e: SubmitEvent) {
    e.preventDefault();
    if (!newAlias.trim() || !newTarget.trim()) return;
    savingAlias = true;
    try {
      await api.setAlias(newAlias.trim(), newTarget.trim());
      toasts.success(`Alias "${newAlias.trim()}" saved`);
      newAlias = '';
      newTarget = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save alias');
    } finally {
      savingAlias = false;
    }
  }

  async function removeAlias(alias: string) {
    try {
      await api.deleteAlias(alias);
      toasts.success(`Deleted alias "${alias}"`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete alias');
    }
  }

  async function submitCustomModel(e: SubmitEvent) {
    e.preventDefault();
    if (!cmAlias.trim() || !cmId.trim()) return;
    savingCustom = true;
    try {
      await api.addCustomModel({
        providerAlias: cmAlias.trim(),
        id: cmId.trim(),
        type: 'llm',
        upstreamModelId: cmUpstream.trim() || undefined
      });
      toasts.success(`Added custom model ${cmAlias.trim()}/${cmId.trim()}`);
      cmId = '';
      cmUpstream = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to add custom model');
    } finally {
      savingCustom = false;
    }
  }

  async function removeCustomModel(entry: CustomModelEntry) {
    try {
      await api.deleteCustomModel(entry.providerAlias, entry.id, entry.type || 'llm');
      toasts.success(`Removed ${entry.providerAlias}/${entry.id}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to remove custom model');
    }
  }

  async function copy(text: string) {
    await navigator.clipboard.writeText(text);
    toasts.success(`Copied ${text}`);
  }

  onMount(load);
</script>

<svelte:head>
  <title>Models & Cooldowns · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Models &amp; Cooldowns</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Inspect live routable models, recover rate-limited seats, and manage aliases, custom models,
        and exclusions.
      </p>
    </div>

    <div class="flex items-center gap-2">
      <a href="/" class="btn btn-secondary btn-sm">
        <Icon name="radio" size={14} class="text-accent" />
        <span>Public Status</span>
      </a>
      <button type="button" class="btn btn-secondary btn-sm" disabled={loading} onclick={load}>
        <Icon name="refresh" size={14} class={loading ? 'animate-spin' : ''} />
        <span>Refresh</span>
      </button>
    </div>
  </div>

  <!-- Cooldown Recovery Strip -->
  {#if cooldowns.length > 0}
    <section class="sheet overflow-hidden border-warning/40">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border bg-warning-soft px-4 py-3">
        <div class="flex items-center gap-2 text-sm font-semibold text-warning">
          <Icon name="alert" size={16} />
          <span>Active Cooldowns &amp; Unavailable Locks ({cooldowns.length})</span>
        </div>
        <button type="button" class="btn btn-primary btn-sm" onclick={() => clearCooldown()}>
          <Icon name="zap" size={13} />
          <span>Clear All Cooldowns</span>
        </button>
      </div>
      <div class="divide-y divide-border">
        {#each cooldowns as item}
          <div class="flex flex-wrap items-center justify-between gap-3 px-4 py-2.5 text-xs">
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-2">
                <ProviderIcon
                  providerId={item.provider}
                  modelId={`${item.provider}/${item.model}`}
                  label={item.provider}
                  size={18}
                />
                <span class="font-mono font-semibold text-ink">
                  {item.provider}/{item.model}
                </span>
                <StatusPill status={item.status} />
                {#if item.remainingMs}
                  <span class="font-mono text-warning tnum">
                    {formatRemaining(item.remainingMs)} remaining
                  </span>
                {/if}
                <span class="text-subtle">({item.connectionName})</span>
              </div>
              {#if item.lastError}
                <p class="mt-0.5 max-w-xl truncate font-mono text-[11px] text-subtle">
                  {item.lastError}
                </p>
              {/if}
            </div>
            <button
              type="button"
              class="btn btn-secondary btn-sm shrink-0"
              onclick={() => clearCooldown(item)}
            >
              Reset Lock
            </button>
          </div>
        {/each}
      </div>
    </section>
  {/if}

  <!-- Workspace Tabs -->
  <div class="inline-flex flex-wrap rounded-lg border border-border bg-panel p-0.5 text-xs">
    {#each [
      { id: 'catalog', label: `Catalog (${models.length})` },
      { id: 'aliases', label: `Aliases (${Object.keys(aliases).length})` },
      { id: 'custom', label: `Custom Models (${customModels.length})` },
      { id: 'disabled', label: `Disabled (${disabledEntries.length})` }
    ] as tab}
      <button
        type="button"
        class="rounded-md px-3 py-1.5 font-medium transition-colors"
        class:bg-accent={activeTab === tab.id}
        class:text-accent-ink={activeTab === tab.id}
        class:text-subtle={activeTab !== tab.id}
        class:hover:text-ink={activeTab !== tab.id}
        onclick={() => (activeTab = tab.id as 'catalog' | 'aliases' | 'custom' | 'disabled')}
      >
        {tab.label}
      </button>
    {/each}
  </div>

  {#if activeTab === 'catalog'}
    <section class="sheet overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-3 border-b border-border bg-rail/60 px-4 py-3">
        <div class="relative w-full sm:max-w-sm">
          <Icon
            name="search"
            size={14}
            class="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-subtle"
          />
          <input
            bind:value={search}
            type="search"
            class="field pl-9"
            placeholder="Filter catalog models…"
          />
        </div>
        <span class="font-mono text-xs text-subtle tnum">
          {filteredModels.length} shown
        </span>
      </div>

      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead>
            <tr
              class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase"
            >
              <th class="px-4 py-2.5">Model ID</th>
              <th class="hidden px-3 py-2.5 sm:table-cell">Owner</th>
              <th class="hidden px-3 py-2.5 md:table-cell">Context / Out</th>
              <th class="px-4 py-2.5 text-right">Actions</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each filteredModels.slice(0, 120) as m (m.id)}
              {@const ping = pingBadges[m.id]}
              <tr class="hover:bg-panel-subtle/60">
                <td class="px-4 py-2.5">
                  <div class="flex flex-wrap items-center gap-2">
                    <ProviderIcon
                      providerId={m.owned_by}
                      modelId={m.id}
                      label={m.owned_by ?? m.id}
                      size={18}
                    />
                    <span class="font-mono text-[13px] font-medium text-ink">{m.id}</span>
                    {#if ping}
                      <span
                        class="pill font-mono tnum {ping.ok ? 'pill-operational' : 'pill-degraded'}"
                      >
                        {ping.ok ? `${ping.latencyMs}ms` : 'failed'}
                      </span>
                    {/if}
                  </div>
                </td>
                <td class="hidden px-3 py-2.5 font-mono text-subtle sm:table-cell">
                  <span class="inline-flex items-center gap-1.5">
                    {#if m.owned_by}
                      <ProviderIcon providerId={m.owned_by} label={m.owned_by} size={14} />
                    {/if}
                    <span>{m.owned_by ?? '—'}</span>
                  </span>
                </td>
                <td class="hidden px-3 py-2.5 font-mono text-subtle tnum md:table-cell">
                  {formatContext(m.context_length)} / {formatContext(m.max_completion_tokens)}
                </td>
                <td class="px-4 py-2.5 text-right">
                  <div class="inline-flex items-center gap-1.5">
                    <button
                      type="button"
                      class="btn btn-secondary btn-sm"
                      disabled={pingingId === m.id}
                      onclick={() => pingModel(m.id)}
                    >
                      <Icon name="zap" size={12} />
                      <span>{pingingId === m.id ? '…' : 'Ping'}</span>
                    </button>
                    <button
                      type="button"
                      class="btn btn-ghost btn-sm h-7 w-7 px-0"
                      onclick={() => copy(m.id)}
                      aria-label="Copy {m.id}"
                    >
                      <Icon name="copy" size={13} />
                    </button>
                    {#if m.owned_by !== 'combo' && m.id.includes('/')}
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm text-subtle hover:text-danger"
                        onclick={() => disableModel(m)}
                      >
                        Hide
                      </button>
                    {/if}
                  </div>
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </section>
  {:else if activeTab === 'aliases'}
    <form class="sheet grid gap-3 p-4 sm:grid-cols-5" onsubmit={addAlias}>
      <div class="sm:col-span-2">
        <label class="label" for="alias-short">Alias Name</label>
        <input id="alias-short" class="field font-mono" placeholder="e.g. fast" bind:value={newAlias} required />
      </div>
      <div class="sm:col-span-2">
        <label class="label" for="alias-target">Target Model</label>
        <input
          id="alias-target"
          class="field font-mono"
          placeholder="e.g. openai/gpt-4o-mini"
          bind:value={newTarget}
          required
        />
      </div>
      <div class="flex items-end">
        <button type="submit" class="btn btn-primary w-full" disabled={savingAlias}>
          {savingAlias ? 'Saving…' : 'Save Alias'}
        </button>
      </div>
    </form>

    <section class="sheet overflow-hidden">
      {#if Object.keys(aliases).length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">No model aliases defined yet.</div>
      {:else}
        <div class="divide-y divide-border">
          {#each Object.entries(aliases) as [alias, target] (alias)}
            <div class="flex flex-wrap items-center justify-between gap-2 px-4 py-3 text-xs">
              <div class="flex items-center gap-2 font-mono">
                <span class="font-semibold text-ink">{alias}</span>
                <Icon name="arrow-right" size={13} class="text-subtle" />
                <span class="text-accent">{target}</span>
              </div>
              <button type="button" class="btn btn-danger btn-sm" onclick={() => removeAlias(alias)}>
                <Icon name="trash" size={13} />
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {:else if activeTab === 'custom'}
    <form class="sheet grid gap-3 p-4 sm:grid-cols-4" onsubmit={submitCustomModel}>
      <div>
        <label class="label" for="cm-alias">Provider Alias</label>
        <input id="cm-alias" class="field font-mono" placeholder="openai" bind:value={cmAlias} required />
      </div>
      <div>
        <label class="label" for="cm-id">Model ID</label>
        <input id="cm-id" class="field font-mono" placeholder="my-finetuned-model" bind:value={cmId} required />
      </div>
      <div>
        <label class="label" for="cm-up">Upstream ID Override (optional)</label>
        <input id="cm-up" class="field font-mono" placeholder="ft:gpt-4o:..." bind:value={cmUpstream} />
      </div>
      <div class="flex items-end">
        <button type="submit" class="btn btn-primary w-full" disabled={savingCustom}>
          {savingCustom ? 'Adding…' : 'Add Custom Model'}
        </button>
      </div>
    </form>

    <section class="sheet overflow-hidden">
      {#if customModels.length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">No custom models added yet.</div>
      {:else}
        <div class="divide-y divide-border">
          {#each customModels as cm (`${cm.providerAlias}/${cm.id}`)}
            <div class="flex items-center justify-between gap-2 px-4 py-3 text-xs">
              <div class="font-mono">
                <span class="font-semibold text-ink">{cm.providerAlias}/{cm.id}</span>
                {#if cm.upstreamModelId}
                  <span class="ml-2 text-subtle">→ {cm.upstreamModelId}</span>
                {/if}
              </div>
              <button
                type="button"
                class="btn btn-danger btn-sm"
                onclick={() => removeCustomModel(cm)}
              >
                <Icon name="trash" size={13} />
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {:else}
    <section class="sheet overflow-hidden">
      {#if disabledEntries.length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">
          No models are currently hidden from `/v1/models` and the status board.
        </div>
      {:else}
        <div class="divide-y divide-border">
          {#each disabledEntries as entry (`${entry.providerAlias}/${entry.modelId}`)}
            <div class="flex items-center justify-between gap-2 px-4 py-3 text-xs">
              <span class="font-mono text-ink">{entry.providerAlias}/{entry.modelId}</span>
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => enableDisabled(entry.providerAlias, entry.modelId)}
              >
                Re-enable
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {/if}
</div>
