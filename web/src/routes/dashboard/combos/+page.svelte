<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import type { Combo, ModelCatalogItem } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = $state(true);
  let combos = $state<Combo[]>([]);
  let catalogModels = $state<ModelCatalogItem[]>([]);

  let showForm = $state(false);
  let editingId = $state<string | null>(null);
  let comboName = $state('');
  let seats = $state<string[]>([]);
  let seatInput = $state('');
  let saving = $state(false);
  let confirmDeleteId = $state<string | null>(null);

  async function load() {
    loading = true;
    try {
      const [cRes, mRes] = await Promise.all([
        api.listCombos(),
        api.listModels().catch(() => ({ object: 'list', data: [] }))
      ]);
      combos = cRes.combos;
      catalogModels = mRes.data;
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load combos');
    } finally {
      loading = false;
    }
  }

  onMount(load);

  function openNew() {
    editingId = null;
    comboName = '';
    seats = [];
    seatInput = '';
    showForm = true;
  }

  function openEdit(c: Combo) {
    editingId = c.id;
    comboName = c.name;
    seats = [...(c.models || [])];
    seatInput = '';
    showForm = true;
  }

  function addSeat() {
    const val = seatInput.trim();
    if (!val) return;
    seats = [...seats, val];
    seatInput = '';
  }

  function removeSeat(idx: number) {
    seats = seats.filter((_, i) => i !== idx);
  }

  function moveSeat(idx: number, delta: -1 | 1) {
    const target = idx + delta;
    if (target < 0 || target >= seats.length) return;
    const next = [...seats];
    [next[idx], next[target]] = [next[target], next[idx]];
    seats = next;
  }

  async function saveCombo(e: SubmitEvent) {
    e.preventDefault();
    if (saving) return;
    const finalSeats = seatInput.trim() ? [...seats, seatInput.trim()] : seats;
    if (finalSeats.length === 0) {
      toasts.error('Add at least one provider/model seat');
      return;
    }
    saving = true;
    try {
      if (editingId) {
        await api.updateCombo(editingId, {
          name: comboName.trim(),
          models: finalSeats
        });
        toasts.success('Combo updated');
      } else {
        await api.createCombo({
          name: comboName.trim(),
          models: finalSeats
        });
        toasts.success('Combo created');
      }
      showForm = false;
      editingId = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save combo');
    } finally {
      saving = false;
    }
  }

  async function removeCombo(id: string) {
    try {
      await api.deleteCombo(id);
      confirmDeleteId = null;
      toasts.success('Combo deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete combo');
    }
  }

  async function copyName(name: string) {
    try {
      await navigator.clipboard.writeText(name);
      toasts.success(`Copied "${name}"`);
    } catch {
      toasts.error('Clipboard write blocked');
    }
  }
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Model Combos</h1>
      <p class="mt-0.5 text-sm text-muted">
        Ordered failover and sticky round-robin pools across multiple providers and models.
      </p>
    </div>
    <button
      type="button"
      onclick={openNew}
      class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
    >
      <Icon name="plus" size={14} />
      <span>New Combo</span>
    </button>
  </div>

  {#if showForm}
    <form onsubmit={saveCombo} class="space-y-4 rounded-lg border border-border-strong bg-panel p-4">
      <div class="flex items-center justify-between">
        <h2 class="text-sm font-semibold text-ink">
          {editingId ? 'Edit Combo' : 'Create Model Combo'}
        </h2>
        <button
          type="button"
          onclick={() => (showForm = false)}
          class="text-subtle hover:text-ink"
          aria-label="Close form"
        >
          <Icon name="x" size={16} />
        </button>
      </div>

      <div>
        <label for="combo-name" class="mb-1 block text-xs font-medium text-muted">
          Combo Name (used as the client <code class="font-mono">model</code> parameter)
        </label>
        <input
          id="combo-name"
          type="text"
          required
          pattern="[A-Za-z0-9._\-]+"
          bind:value={comboName}
          placeholder="e.g. coding-smart"
          class="w-full max-w-md rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
        />
        <p class="mt-1 text-[11px] text-subtle">
          Allowed characters: letters, numbers, <code class="font-mono">-</code>, <code class="font-mono">_</code>, <code class="font-mono">.</code>
        </p>
      </div>

      <div>
        <label for="combo-seat-input" class="mb-1 block text-xs font-medium text-muted">
          Add Model Seat (<code class="font-mono">provider/model</code>)
        </label>
        <div class="flex gap-2">
          <input
            id="combo-seat-input"
            type="text"
            list="catalog-model-suggestions"
            bind:value={seatInput}
            onkeydown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                addSeat();
              }
            }}
            placeholder="e.g. anthropic/claude-sonnet-4-5 or openai/gpt-4o"
            class="flex-1 rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
          />
          <datalist id="catalog-model-suggestions">
            {#each catalogModels as m (m.id)}
              <option value={m.id}></option>
            {/each}
          </datalist>
          <button
            type="button"
            onclick={addSeat}
            class="inline-flex items-center gap-1 rounded-md border border-border bg-elevated px-3 py-2 text-xs font-medium text-ink hover:border-border-strong"
          >
            <Icon name="plus" size={13} />
            <span>Add</span>
          </button>
        </div>

        {#if seats.length > 0}
          <ol class="mt-3 divide-y divide-border overflow-hidden rounded-md border border-border bg-canvas">
            {#each seats as seat, idx (`${seat}-${idx}`)}
              <li class="flex items-center justify-between gap-2 px-3 py-2 text-xs">
                <div class="flex items-center gap-2.5">
                  <span class="w-5 font-mono text-subtle tabular-nums">{idx + 1}.</span>
                  <code class="font-mono text-ink">{seat}</code>
                </div>
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    disabled={idx === 0}
                    onclick={() => moveSeat(idx, -1)}
                    class="inline-flex h-6 w-6 items-center justify-center rounded border border-border text-muted hover:text-ink disabled:opacity-30"
                    aria-label="Move up"
                  >
                    <Icon name="arrow-up" size={12} />
                  </button>
                  <button
                    type="button"
                    disabled={idx === seats.length - 1}
                    onclick={() => moveSeat(idx, 1)}
                    class="inline-flex h-6 w-6 items-center justify-center rounded border border-border text-muted hover:text-ink disabled:opacity-30"
                    aria-label="Move down"
                  >
                    <Icon name="arrow-down" size={12} />
                  </button>
                  <button
                    type="button"
                    onclick={() => removeSeat(idx)}
                    class="inline-flex h-6 w-6 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
                    aria-label="Remove seat"
                  >
                    <Icon name="x" size={12} />
                  </button>
                </div>
              </li>
            {/each}
          </ol>
        {/if}
      </div>

      <div class="flex items-center justify-end gap-2">
        <button
          type="button"
          onclick={() => (showForm = false)}
          class="rounded-md border border-border px-3 py-1.5 text-xs font-medium text-muted hover:text-ink"
        >
          Cancel
        </button>
        <button
          type="submit"
          disabled={saving}
          class="rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
        >
          {saving ? 'Saving…' : editingId ? 'Save Combo' : 'Create Combo'}
        </button>
      </div>
    </form>
  {/if}

  <section class="overflow-hidden rounded-lg border border-border bg-panel">
    {#if loading}
      <div class="space-y-2 p-4">
        <div class="h-12 animate-pulse rounded bg-elevated"></div>
        <div class="h-12 animate-pulse rounded bg-elevated"></div>
      </div>
    {:else if combos.length === 0}
      <div class="px-4 py-10 text-center">
        <p class="text-sm font-medium text-ink">No model combos configured</p>
        <p class="mt-1 text-xs text-muted">
          Group multiple models under one virtual model name for automatic failover and load balancing.
        </p>
        <button
          type="button"
          onclick={openNew}
          class="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Create First Combo</span>
        </button>
      </div>
    {:else}
      <div class="divide-y divide-border">
        {#each combos as combo (combo.id)}
          <div class="flex flex-wrap items-start justify-between gap-4 px-4 py-3.5">
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <button
                  type="button"
                  onclick={() => copyName(combo.name)}
                  class="font-mono text-sm font-semibold text-ink hover:text-accent"
                  title="Click to copy combo name"
                >
                  {combo.name}
                </button>
                <span class="rounded bg-elevated px-1.5 py-0.5 font-mono text-[11px] text-subtle tabular-nums">
                  {combo.models.length} {combo.models.length === 1 ? 'seat' : 'seats'}
                </span>
              </div>
              <div class="mt-2 flex flex-wrap gap-1.5">
                {#each combo.models as m, i (`${m}-${i}`)}
                  <span class="inline-flex items-center gap-1.5 rounded border border-border bg-canvas px-2 py-0.5 font-mono text-[11px] text-muted">
                    <span class="text-subtle tabular-nums">{i + 1}</span>
                    <span>{m}</span>
                  </span>
                {/each}
              </div>
            </div>

            <div class="shrink-0">
              {#if confirmDeleteId === combo.id}
                <div class="inline-flex items-center gap-1.5">
                  <button
                    type="button"
                    onclick={() => removeCombo(combo.id)}
                    class="rounded bg-danger px-2 py-1 text-[11px] font-medium text-white"
                  >
                    Delete
                  </button>
                  <button
                    type="button"
                    onclick={() => (confirmDeleteId = null)}
                    class="rounded border border-border px-2 py-1 text-[11px] text-muted hover:text-ink"
                  >
                    Cancel
                  </button>
                </div>
              {:else}
                <div class="inline-flex items-center gap-1">
                  <button
                    type="button"
                    onclick={() => openEdit(combo)}
                    class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-border-strong hover:text-ink"
                    aria-label={`Edit ${combo.name}`}
                  >
                    <Icon name="edit" size={13} />
                  </button>
                  <button
                    type="button"
                    onclick={() => (confirmDeleteId = combo.id)}
                    class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
                    aria-label={`Delete ${combo.name}`}
                  >
                    <Icon name="trash" size={13} />
                  </button>
                </div>
              {/if}
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>
