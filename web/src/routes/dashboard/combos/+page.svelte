<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { Combo, ComboPresetItem, GatewaySettings } from '$lib/types';

  const STRATEGIES = ['fallback', 'round-robin', 'smart', 'fusion'] as const;

  let loading = $state(true);
  let combos = $state<Combo[]>([]);
  let catalog = $state<string[]>([]);
  let comboStrategies = $state<Record<string, string>>({});
  let defaultStrategy = $state('fallback');

  // Create / Edit drawer
  let showEditor = $state(false);
  let editingId = $state<string | null>(null);
  let name = $state('');
  let selectedModels = $state<string[]>([]);
  let modelInput = $state('');
  let saving = $state(false);

  // Presets preview
  let showPresets = $state(false);
  let presetSource = $state<'claude' | 'cursor'>('claude');
  let presetItems = $state<ComboPresetItem[]>([]);
  let presetToCreate = $state(0);
  let presetLoading = $state(false);
  let importingPresets = $state(false);

  async function load() {
    loading = true;
    try {
      const [c, m, s] = await Promise.all([
        api.listCombos(),
        api.listModels().catch(() => ({ object: 'list', data: [] })),
        api.getSettings().catch(() => ({}) as GatewaySettings)
      ]);
      combos = c.combos ?? [];
      catalog = (m.data ?? []).filter((x) => x.owned_by !== 'combo').map((x) => x.id);
      comboStrategies = (s.comboStrategies as Record<string, string> | undefined) ?? {};
      defaultStrategy = String(s.comboStrategy ?? 'fallback');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load combos');
    } finally {
      loading = false;
    }
  }

  function openCreate() {
    editingId = null;
    name = '';
    selectedModels = [];
    modelInput = '';
    showEditor = true;
    showPresets = false;
  }

  function openEdit(combo: Combo) {
    editingId = combo.id;
    name = combo.name;
    selectedModels = [...combo.models];
    modelInput = '';
    showEditor = true;
    showPresets = false;
  }

  function addModelToCombo() {
    const m = modelInput.trim();
    if (!m) return;
    if (!selectedModels.includes(m)) {
      selectedModels = [...selectedModels, m];
    }
    modelInput = '';
  }

  function removeModel(idx: number) {
    selectedModels = selectedModels.filter((_, i) => i !== idx);
  }

  function moveModel(idx: number, delta: -1 | 1) {
    const target = idx + delta;
    if (target < 0 || target >= selectedModels.length) return;
    const copy = [...selectedModels];
    const [item] = copy.splice(idx, 1);
    copy.splice(target, 0, item);
    selectedModels = copy;
  }

  async function saveCombo(e: SubmitEvent) {
    e.preventDefault();
    if (!name.trim()) return;
    saving = true;
    try {
      if (editingId) {
        await api.updateCombo(editingId, { name: name.trim(), models: selectedModels });
        toasts.success(`Updated combo "${name.trim()}"`);
      } else {
        await api.createCombo({ name: name.trim(), models: selectedModels });
        toasts.success(`Created combo "${name.trim()}"`);
      }
      showEditor = false;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save combo');
    } finally {
      saving = false;
    }
  }

  async function updateComboStrategy(comboName: string, strategy: string) {
    const next = { ...comboStrategies };
    if (strategy === defaultStrategy) {
      delete next[comboName];
    } else {
      next[comboName] = strategy;
    }
    try {
      await api.patchSettings({ comboStrategies: next });
      comboStrategies = next;
      toasts.success(`Set ${comboName} strategy to ${strategy}`);
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update strategy');
    }
  }

  async function deleteCombo(combo: Combo) {
    if (!confirm(`Delete combo "${combo.name}"?`)) return;
    try {
      await api.deleteCombo(combo.id);
      toasts.success(`Deleted combo "${combo.name}"`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete combo');
    }
  }

  async function loadPresets(source: 'claude' | 'cursor') {
    presetSource = source;
    presetLoading = true;
    showPresets = true;
    showEditor = false;
    try {
      const res = await api.previewComboPresets(source);
      presetItems = res.items ?? [];
      presetToCreate = res.toCreate ?? 0;
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load presets');
    } finally {
      presetLoading = false;
    }
  }

  async function importPresets() {
    importingPresets = true;
    try {
      const res = await api.createComboPresets(presetSource);
      toasts.success(
        `Created ${res.createdCount} ${presetSource} preset(s) (${res.skippedCount} already existed)`
      );
      showPresets = false;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to import presets');
    } finally {
      importingPresets = false;
    }
  }

  async function copyName(comboName: string) {
    await navigator.clipboard.writeText(comboName);
    toasts.success(`Copied "${comboName}"`);
  }

  onMount(load);
</script>

<svelte:head>
  <title>Model Combos · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Model Combos</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Virtual model endpoints that fan across ordered providers with fallback, round-robin, smart
        complexity routing, or multi-model fusion.
      </p>
    </div>

    <div class="flex flex-wrap items-center gap-2">
      <button type="button" class="btn btn-primary btn-sm" onclick={openCreate}>
        <Icon name="plus" size={14} />
        <span>New Combo</span>
      </button>
      <button type="button" class="btn btn-secondary btn-sm" onclick={() => loadPresets('claude')}>
        <Icon name="download" size={14} />
        <span>Claude Presets</span>
      </button>
      <button type="button" class="btn btn-secondary btn-sm" onclick={() => loadPresets('cursor')}>
        <Icon name="download" size={14} />
        <span>Cursor Presets</span>
      </button>
    </div>
  </div>

  {#if showPresets}
    <section class="sheet space-y-4 p-5">
      <div class="flex items-center justify-between border-b border-border pb-3">
        <div>
          <h2 class="text-sm font-semibold text-ink capitalize">
            {presetSource} Combo Presets
          </h2>
          <p class="text-xs text-subtle">
            {presetToCreate} new combo(s) ready to create; existing names are skipped safely.
          </p>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-sm h-7 w-7 px-0"
          onclick={() => (showPresets = false)}
        >
          <Icon name="x" size={14} />
        </button>
      </div>

      {#if presetLoading}
        <div class="py-6 text-center text-xs text-subtle">Loading preset definitions…</div>
      {:else}
        <div class="grid max-h-60 gap-2 overflow-y-auto sm:grid-cols-2 lg:grid-cols-3">
          {#each presetItems as item (item.name)}
            <div class="sheet-subtle flex items-center justify-between gap-2 px-3 py-2 text-xs">
              <div class="min-w-0">
                <div class="truncate font-mono font-semibold text-ink">{item.name}</div>
                <div class="truncate font-mono text-[11px] text-subtle">{item.models[0]}</div>
              </div>
              <span class="pill {item.exists ? 'pill-neutral' : 'pill-operational'}">
                {item.exists ? 'Exists' : 'New'}
              </span>
            </div>
          {/each}
        </div>
        <div class="flex justify-end gap-2 border-t border-border pt-3">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => (showPresets = false)}
          >
            Cancel
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            disabled={importingPresets || presetToCreate === 0}
            onclick={importPresets}
          >
            {importingPresets ? 'Creating…' : `Create ${presetToCreate} Preset(s)`}
          </button>
        </div>
      {/if}
    </section>
  {/if}

  {#if showEditor}
    <form class="sheet space-y-4 p-5" onsubmit={saveCombo}>
      <div class="flex items-center justify-between border-b border-border pb-3">
        <h2 class="text-sm font-semibold text-ink">
          {editingId ? 'Edit Model Combo' : 'Create Model Combo'}
        </h2>
        <button
          type="button"
          class="btn btn-ghost btn-sm h-7 w-7 px-0"
          onclick={() => (showEditor = false)}
        >
          <Icon name="x" size={14} />
        </button>
      </div>

      <div class="grid gap-4 sm:grid-cols-2">
        <div>
          <label class="label" for="combo-name">Combo Name (client model ID)</label>
          <input
            id="combo-name"
            class="field font-mono"
            placeholder="e.g. coding-primary"
            bind:value={name}
            required
          />
          <p class="mt-1 text-[11px] text-subtle">Allowed: letters, numbers, `-`, `_`, `.`</p>
        </div>

        <div>
          <label class="label" for="combo-model-add">Add Target Model</label>
          <div class="flex gap-2">
            <input
              id="combo-model-add"
              list="combo-catalog-list"
              class="field font-mono"
              placeholder="provider/model-id"
              bind:value={modelInput}
              onkeydown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  addModelToCombo();
                }
              }}
            />
            <button type="button" class="btn btn-secondary" onclick={addModelToCombo}>Add</button>
          </div>
          <datalist id="combo-catalog-list">
            {#each catalog as m}
              <option value={m}></option>
            {/each}
          </datalist>
        </div>
      </div>

      <div>
        <div class="label">Ordered Target Pipeline ({selectedModels.length})</div>
        {#if selectedModels.length === 0}
          <div class="rounded-lg border border-dashed border-border p-4 text-center text-xs text-subtle">
            Add at least one <code class="font-mono">provider/model</code> target above.
          </div>
        {:else}
          <div class="space-y-1.5">
            {#each selectedModels as m, idx (m)}
              <div class="sheet-subtle flex items-center justify-between gap-2 px-3 py-2 text-xs">
                <div class="flex min-w-0 items-center gap-2.5">
                  <span
                    class="flex h-5 w-5 shrink-0 items-center justify-center rounded bg-accent-soft font-mono text-[11px] font-semibold text-accent tnum"
                  >
                    {idx + 1}
                  </span>
                  <ProviderIcon modelId={m} label={m} size={16} />
                  <span class="truncate font-mono text-ink">{m}</span>
                </div>
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm h-6 w-6 px-0"
                    disabled={idx === 0}
                    onclick={() => moveModel(idx, -1)}
                    aria-label="Move up"
                  >
                    <Icon name="arrow-up" size={12} />
                  </button>
                  <button
                    type="button"
                    class="btn btn-ghost btn-sm h-6 w-6 px-0"
                    disabled={idx === selectedModels.length - 1}
                    onclick={() => moveModel(idx, 1)}
                    aria-label="Move down"
                  >
                    <Icon name="arrow-down" size={12} />
                  </button>
                  <button
                    type="button"
                    class="btn btn-danger btn-sm h-6 w-6 px-0"
                    onclick={() => removeModel(idx)}
                    aria-label="Remove target"
                  >
                    <Icon name="x" size={12} />
                  </button>
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>

      <div class="flex justify-end gap-2 border-t border-border pt-3">
        <button type="button" class="btn btn-secondary btn-sm" onclick={() => (showEditor = false)}>
          Cancel
        </button>
        <button type="submit" class="btn btn-primary btn-sm" disabled={saving || !name.trim()}>
          {saving ? 'Saving…' : editingId ? 'Update Combo' : 'Create Combo'}
        </button>
      </div>
    </form>
  {/if}

  <section class="sheet overflow-hidden">
    {#if loading}
      <div class="px-6 py-10 text-center text-sm text-subtle">Loading combos…</div>
    {:else if combos.length === 0}
      <div class="px-6 py-12 text-center">
        <p class="text-sm font-medium text-ink">No model combos created yet</p>
        <p class="mt-1 text-xs text-subtle">
          Combos let clients pass a single stable model name while 9Router automatically fails over
          across providers.
        </p>
        <button type="button" class="btn btn-primary btn-sm mt-4" onclick={openCreate}>
          <Icon name="plus" size={14} />
          <span>Create First Combo</span>
        </button>
      </div>
    {:else}
      <div class="divide-y divide-border">
        {#each combos as combo (combo.id)}
          {@const strat = comboStrategies[combo.name] ?? defaultStrategy}
          <div class="flex flex-col gap-3 px-4 py-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="min-w-0 flex-1">
              <div class="flex flex-wrap items-center gap-2">
                <span class="font-mono text-sm font-semibold text-ink">{combo.name}</span>
                <span class="pill pill-combo font-mono">{strat}</span>
                <span class="text-xs text-subtle tnum">{combo.models.length} targets</span>
              </div>

              <div class="mt-2 flex flex-wrap items-center gap-1.5">
                {#each combo.models as model, idx}
                  <span
                    class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel-subtle px-2 py-1 font-mono text-[11px] text-ink-secondary"
                  >
                    <span class="text-[10px] font-semibold text-accent tnum">{idx + 1}</span>
                    <ProviderIcon modelId={model} label={model} size={14} />
                    <span>{model}</span>
                  </span>
                {/each}
              </div>
            </div>

            <div class="flex flex-wrap items-center gap-2">
              <select
                class="field h-8 w-32 py-1 text-xs"
                value={strat}
                aria-label="Strategy for {combo.name}"
                onchange={(e) => updateComboStrategy(combo.name, e.currentTarget.value)}
              >
                {#each STRATEGIES as s}
                  <option value={s}>{s}</option>
                {/each}
              </select>

              <button
                type="button"
                class="btn btn-secondary btn-sm h-8"
                onclick={() => copyName(combo.name)}
                title="Copy combo model ID"
              >
                <Icon name="copy" size={13} />
              </button>
              <button
                type="button"
                class="btn btn-secondary btn-sm h-8"
                onclick={() => openEdit(combo)}
              >
                Edit
              </button>
              <button
                type="button"
                class="btn btn-danger btn-sm h-8"
                onclick={() => deleteCombo(combo)}
                aria-label="Delete combo"
              >
                <Icon name="trash" size={13} />
              </button>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>
