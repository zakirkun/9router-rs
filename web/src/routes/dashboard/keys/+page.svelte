<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatNumber, formatTimestamp, formatUsd, maskSecret } from '$lib/api';
  import type { ApiKeyItem } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let loading = $state(true);
  let keys = $state<ApiKeyItem[]>([]);
  let revealedIds = $state<Record<string, boolean>>({});
  let createdKeyBanner = $state<{ name: string; key: string } | null>(null);

  // Form state
  let showForm = $state(false);
  let editingId = $state<string | null>(null);
  let keyName = $state('');
  let keyNote = $state('');
  let restricted = $state(false);
  let allowText = $state('');
  let hasLimit = $state(false);
  let limitType = $state<'usd' | 'tokens'>('usd');
  let limitValue = $state('10');
  let limitReset = $state<'never' | 'daily' | 'weekly' | 'monthly'>('monthly');
  let expiresAt = $state('');
  let saving = $state(false);
  let confirmDeleteId = $state<string | null>(null);

  async function load() {
    loading = true;
    try {
      const res = await api.listKeys();
      keys = res.keys;
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load API keys');
    } finally {
      loading = false;
    }
  }

  onMount(load);

  function openCreate() {
    editingId = null;
    keyName = '';
    keyNote = '';
    restricted = false;
    allowText = '';
    hasLimit = false;
    limitType = 'usd';
    limitValue = '10';
    limitReset = 'monthly';
    expiresAt = '';
    showForm = true;
  }

  function openEdit(k: ApiKeyItem) {
    editingId = k.id;
    keyName = k.name || '';
    keyNote = k.note || '';
    restricted = Boolean(k.access?.restricted);
    allowText = (k.access?.allow || []).join('\n');
    if (k.limit) {
      hasLimit = true;
      limitType = k.limit.type;
      limitValue = String(k.limit.value);
      limitReset = k.limit.reset;
    } else {
      hasLimit = false;
      limitType = 'usd';
      limitValue = '10';
      limitReset = 'monthly';
    }
    expiresAt = k.expiresAt ? k.expiresAt.slice(0, 16) : '';
    showForm = true;
  }

  async function saveKey(e: SubmitEvent) {
    e.preventDefault();
    if (saving) return;
    saving = true;
    try {
      const limitPayload = hasLimit
        ? {
            type: limitType,
            value: Number(limitValue),
            reset: limitReset
          }
        : null;
      const expiryIso = expiresAt.trim() ? new Date(expiresAt).toISOString() : null;

      if (editingId) {
        const allow = allowText
          .split(/[\n,]/)
          .map((s) => s.trim())
          .filter(Boolean);
        await api.updateKey(editingId, {
          name: keyName.trim(),
          note: keyNote.trim() || null,
          access: { restricted, allow },
          limit: limitPayload,
          expiresAt: expiryIso
        });
        toasts.success('API key updated');
      } else {
        const res = await api.createKey({
          name: keyName.trim(),
          limit: limitPayload,
          expiresAt: expiryIso
        });
        createdKeyBanner = { name: res.name, key: res.key };
        // If user configured note or model restrictions during creation, apply immediately
        if (keyNote.trim() || restricted) {
          const allow = allowText
            .split(/[\n,]/)
            .map((s) => s.trim())
            .filter(Boolean);
          await api.updateKey(res.id, {
            note: keyNote.trim() || null,
            access: { restricted, allow }
          });
        }
        toasts.success('API key created');
      }
      showForm = false;
      editingId = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save API key');
    } finally {
      saving = false;
    }
  }

  async function toggleActive(k: ApiKeyItem) {
    try {
      await api.updateKey(k.id, { isActive: !k.isActive });
      keys = keys.map((item) => (item.id === k.id ? { ...item, isActive: !k.isActive } : item));
      toasts.success(k.isActive ? 'Key disabled' : 'Key enabled');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update key');
    }
  }

  async function removeKey(id: string) {
    try {
      await api.deleteKey(id);
      confirmDeleteId = null;
      toasts.success('API key deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete key');
    }
  }

  async function copyKey(val: string) {
    try {
      await navigator.clipboard.writeText(val);
      toasts.success('API key copied');
    } catch {
      toasts.error('Clipboard write blocked');
    }
  }
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">API Keys</h1>
      <p class="mt-0.5 text-sm text-muted">
        Client keys with optional model allow-lists, USD or token budgets, and expiration dates.
      </p>
    </div>
    <button
      type="button"
      onclick={openCreate}
      class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
    >
      <Icon name="plus" size={14} />
      <span>Generate Key</span>
    </button>
  </div>

  {#if createdKeyBanner}
    <div class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-success bg-panel p-4">
      <div class="min-w-0 flex-1">
        <div class="text-xs font-medium text-success">
          New API key created: {createdKeyBanner.name}
        </div>
        <code class="mt-1 block break-all font-mono text-xs text-ink">{createdKeyBanner.key}</code>
      </div>
      <div class="flex items-center gap-2">
        <button
          type="button"
          onclick={() => createdKeyBanner && copyKey(createdKeyBanner.key)}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
        >
          <Icon name="copy" size={13} />
          <span>Copy Key</span>
        </button>
        <button
          type="button"
          onclick={() => (createdKeyBanner = null)}
          class="text-subtle hover:text-ink"
          aria-label="Dismiss"
        >
          <Icon name="x" size={15} />
        </button>
      </div>
    </div>
  {/if}

  {#if showForm}
    <form onsubmit={saveKey} class="space-y-4 rounded-lg border border-border-strong bg-panel p-4">
      <div class="flex items-center justify-between">
        <h2 class="text-sm font-semibold text-ink">
          {editingId ? 'Edit API Key' : 'Generate API Key'}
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

      <div class="grid gap-3 sm:grid-cols-2">
        <div>
          <label for="key-name" class="mb-1 block text-xs font-medium text-muted">Key Name</label>
          <input
            id="key-name"
            type="text"
            required
            maxlength="100"
            bind:value={keyName}
            placeholder="e.g. Claude Code Laptop"
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>

        <div>
          <label for="key-expiry" class="mb-1 block text-xs font-medium text-muted">
            Expires At (optional)
          </label>
          <input
            id="key-expiry"
            type="datetime-local"
            bind:value={expiresAt}
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
          />
        </div>

        <div class="sm:col-span-2">
          <label for="key-note" class="mb-1 block text-xs font-medium text-muted">
            Note (optional)
          </label>
          <input
            id="key-note"
            type="text"
            maxlength="500"
            bind:value={keyNote}
            placeholder="Internal description or owner"
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>
      </div>

      <!-- Budget limit -->
      <div class="border-t border-border pt-3">
        <label class="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-muted">
          <input type="checkbox" bind:checked={hasLimit} class="rounded border-border" />
          <span>Enforce usage quota limit</span>
        </label>

        {#if hasLimit}
          <div class="mt-3 grid gap-3 sm:grid-cols-3">
            <div>
              <label for="limit-type" class="mb-1 block text-xs font-medium text-muted">
                Unit
              </label>
              <select
                id="limit-type"
                bind:value={limitType}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <option value="usd">USD Cost ($)</option>
                <option value="tokens">Total Tokens</option>
              </select>
            </div>
            <div>
              <label for="limit-value" class="mb-1 block text-xs font-medium text-muted">
                Maximum Value
              </label>
              <input
                id="limit-value"
                type="number"
                required
                step={limitType === 'usd' ? '0.01' : '1'}
                min={limitType === 'usd' ? '0.01' : '1'}
                bind:value={limitValue}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink tabular-nums"
              />
            </div>
            <div>
              <label for="limit-reset" class="mb-1 block text-xs font-medium text-muted">
                Reset Window
              </label>
              <select
                id="limit-reset"
                bind:value={limitReset}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <option value="daily">Daily</option>
                <option value="weekly">Weekly</option>
                <option value="monthly">Monthly</option>
                <option value="never">Never (lifetime)</option>
              </select>
            </div>
          </div>
        {/if}
      </div>

      <!-- Model restrictions -->
      <div class="border-t border-border pt-3">
        <label class="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-muted">
          <input type="checkbox" bind:checked={restricted} class="rounded border-border" />
          <span>Restrict key to specific models / combos</span>
        </label>

        {#if restricted}
          <div class="mt-2.5">
            <label for="key-allow" class="mb-1 block text-xs font-medium text-muted">
              Allowed Models (one per line or comma-separated)
            </label>
            <textarea
              id="key-allow"
              rows="3"
              bind:value={allowText}
              placeholder={"openai/gpt-4o-mini\nanthropic/claude-haiku-4-5"}
              class="w-full rounded-md border border-border bg-canvas p-2.5 font-mono text-xs text-ink"
            ></textarea>
          </div>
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
          {saving ? 'Saving…' : editingId ? 'Save Changes' : 'Generate Key'}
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
    {:else if keys.length === 0}
      <div class="px-4 py-10 text-center">
        <p class="text-sm font-medium text-ink">No API keys created</p>
        <p class="mt-1 text-xs text-muted">
          Generate keys for remote clients, IDE extensions, or scoped team members.
        </p>
        <button
          type="button"
          onclick={openCreate}
          class="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Generate First Key</span>
        </button>
      </div>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-border bg-elevated/60 text-subtle">
            <tr>
              <th class="px-4 py-2.5 font-medium">Name</th>
              <th class="px-4 py-2.5 font-medium">Key</th>
              <th class="px-4 py-2.5 font-medium">Access & Quota</th>
              <th class="px-4 py-2.5 font-medium">Status</th>
              <th class="px-4 py-2.5 text-right font-medium">Actions</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border">
            {#each keys as k (k.id)}
              {@const shown = Boolean(revealedIds[k.id])}
              {@const ls = k.limitStatus}
              <tr class="hover:bg-elevated/40">
                <td class="px-4 py-3">
                  <div class="font-medium text-ink">{k.name || 'Unnamed key'}</div>
                  {#if k.note}
                    <div class="mt-0.5 text-[11px] text-muted">{k.note}</div>
                  {/if}
                  <div class="mt-0.5 text-[11px] text-subtle">
                    Created {formatTimestamp(k.createdAt)}
                  </div>
                </td>

                <td class="px-4 py-3">
                  <div class="flex items-center gap-1.5">
                    <code class="font-mono text-xs text-muted">
                      {shown ? k.key : maskSecret(k.key)}
                    </code>
                    <button
                      type="button"
                      onclick={() => (revealedIds = { ...revealedIds, [k.id]: !shown })}
                      class="inline-flex h-6 w-6 items-center justify-center rounded text-subtle hover:text-ink"
                      aria-label={shown ? 'Mask key' : 'Reveal key'}
                    >
                      <Icon name={shown ? 'eye-off' : 'eye'} size={13} />
                    </button>
                    <button
                      type="button"
                      onclick={() => copyKey(k.key)}
                      class="inline-flex h-6 w-6 items-center justify-center rounded text-subtle hover:text-ink"
                      aria-label="Copy key"
                    >
                      <Icon name="copy" size={13} />
                    </button>
                  </div>
                </td>

                <td class="px-4 py-3">
                  <div class="space-y-1">
                    {#if k.access?.restricted}
                      <span class="inline-block rounded border border-warning/40 px-1.5 py-0.5 text-[11px] text-warning">
                        Restricted ({k.access.allow.length} models)
                      </span>
                    {:else}
                      <span class="text-subtle">All models</span>
                    {/if}

                    {#if k.limit && ls}
                      {@const pct = Math.min(100, Math.round((ls.ratio || 0) * 100))}
                      <div class="max-w-44">
                        <div class="flex justify-between font-mono text-[11px] text-muted tabular-nums">
                          <span>
                            {k.limit.type === 'usd'
                              ? `${formatUsd(ls.used || 0)} / ${formatUsd(k.limit.value)}`
                              : `${formatNumber(ls.used || 0)} / ${formatNumber(k.limit.value)}`}
                          </span>
                          <span>{k.limit.reset}</span>
                        </div>
                        <div class="mt-1 h-1.5 overflow-hidden rounded-full bg-elevated">
                          <div
                            class="h-full rounded-full transition-all"
                            class:bg-danger={ls.blocked}
                            class:bg-accent={!ls.blocked}
                            style:width={`${pct}%`}
                          ></div>
                        </div>
                      </div>
                    {/if}

                    {#if k.expiresAt}
                      <div class="text-[11px]" class:text-danger={ls?.expired} class:text-subtle={!ls?.expired}>
                        {ls?.expired ? 'Expired' : 'Expires'} {formatTimestamp(k.expiresAt)}
                      </div>
                    {/if}
                  </div>
                </td>

                <td class="px-4 py-3">
                  <button
                    type="button"
                    onclick={() => toggleActive(k)}
                    class="inline-flex items-center gap-1.5 rounded-full border px-2 py-0.5 text-[11px] font-medium"
                    class:border-danger={ls?.expired || ls?.blocked}
                    class:text-danger={ls?.expired || ls?.blocked}
                    class:border-success={k.isActive && !ls?.expired && !ls?.blocked}
                    class:text-success={k.isActive && !ls?.expired && !ls?.blocked}
                    class:border-border={!k.isActive && !ls?.expired && !ls?.blocked}
                    class:text-subtle={!k.isActive && !ls?.expired && !ls?.blocked}
                  >
                    {#if ls?.expired}
                      Expired
                    {:else if ls?.blocked}
                      Quota reached
                    {:else if k.isActive}
                      Active
                    {:else}
                      Disabled
                    {/if}
                  </button>
                </td>

                <td class="px-4 py-3 text-right">
                  {#if confirmDeleteId === k.id}
                    <div class="inline-flex items-center gap-1.5">
                      <button
                        type="button"
                        onclick={() => removeKey(k.id)}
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
                        onclick={() => openEdit(k)}
                        class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-border-strong hover:text-ink"
                        aria-label={`Edit ${k.name || 'key'}`}
                      >
                        <Icon name="edit" size={13} />
                      </button>
                      <button
                        type="button"
                        onclick={() => (confirmDeleteId = k.id)}
                        class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
                        aria-label={`Delete ${k.name || 'key'}`}
                      >
                        <Icon name="trash" size={13} />
                      </button>
                    </div>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</div>
