<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatCompact, formatTimestamp, formatUsd, maskSecret } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import Toggle from '$lib/components/Toggle.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { ApiKeyItem } from '$lib/types';

  let loading = $state(true);
  let keys = $state<ApiKeyItem[]>([]);
  let revealed = $state<Record<string, boolean>>({});
  let newlyCreatedKey = $state<string | null>(null);

  // Create form
  let showCreate = $state(false);
  let name = $state('');
  let note = $state('');
  let restricted = $state(false);
  let allowCsv = $state('');
  let limitEnabled = $state(false);
  let limitType = $state<'usd' | 'tokens'>('usd');
  let limitValue = $state(25);
  let limitReset = $state<'never' | 'daily' | 'weekly' | 'monthly'>('monthly');
  let saving = $state(false);

  async function load() {
    loading = true;
    try {
      const res = await api.listKeys();
      keys = res.keys ?? [];
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load API keys');
    } finally {
      loading = false;
    }
  }

  async function createKey(e: SubmitEvent) {
    e.preventDefault();
    saving = true;
    try {
      const allow = allowCsv
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const payload: Record<string, unknown> = {
        name: name.trim() || 'Client Key',
        note: note.trim() || undefined,
        access: { restricted, allow }
      };
      if (limitEnabled) {
        payload.limit = {
          type: limitType,
          value: Number(limitValue) || 0,
          reset: limitReset
        };
      }
      const created = await api.createKey(payload);
      newlyCreatedKey = created.key;
      toasts.success(`Created API key "${created.name}"`);
      showCreate = false;
      name = '';
      note = '';
      restricted = false;
      allowCsv = '';
      limitEnabled = false;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to create API key');
    } finally {
      saving = false;
    }
  }

  async function toggleKeyActive(k: ApiKeyItem) {
    try {
      await api.updateKey(k.id, { isActive: !k.isActive });
      toasts.info(`${k.name || 'Key'} ${k.isActive ? 'revoked' : 'activated'}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update key');
    }
  }

  async function deleteKey(k: ApiKeyItem) {
    if (!confirm(`Delete API key "${k.name || k.id}"?`)) return;
    try {
      await api.deleteKey(k.id);
      toasts.success('API key deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete key');
    }
  }

  async function copy(text: string) {
    await navigator.clipboard.writeText(text);
    toasts.success('Copied API key');
  }

  onMount(load);
</script>

<svelte:head>
  <title>API Keys · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Client API Keys</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Issue scoped bearer keys for remote clients with optional model allowlists and USD/token
        quotas.
      </p>
    </div>

    <div class="flex items-center gap-2">
      <button
        type="button"
        class="btn btn-primary btn-sm"
        onclick={() => (showCreate = !showCreate)}
      >
        <Icon name="plus" size={14} />
        <span>New API Key</span>
      </button>
      <button type="button" class="btn btn-secondary btn-sm" disabled={loading} onclick={load}>
        <Icon name="refresh" size={14} class={loading ? 'animate-spin' : ''} />
        <span>Refresh</span>
      </button>
    </div>
  </div>

  {#if newlyCreatedKey}
    <div
      class="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-success/40 bg-success-soft px-4 py-3 text-xs"
    >
      <div class="min-w-0">
        <div class="font-semibold text-success">New API key created — copy it now</div>
        <code class="mt-1 block break-all font-mono text-ink">{newlyCreatedKey}</code>
      </div>
      <div class="flex items-center gap-2">
        <button
          type="button"
          class="btn btn-primary btn-sm"
          onclick={() => newlyCreatedKey && copy(newlyCreatedKey)}
        >
          <Icon name="copy" size={13} />
          <span>Copy Key</span>
        </button>
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          onclick={() => (newlyCreatedKey = null)}
        >
          Dismiss
        </button>
      </div>
    </div>
  {/if}

  {#if showCreate}
    <form class="sheet space-y-4 p-5" onsubmit={createKey}>
      <div class="flex items-center justify-between border-b border-border pb-3">
        <h2 class="text-sm font-semibold text-ink">Create Client API Key</h2>
        <button
          type="button"
          class="btn btn-ghost btn-sm h-7 w-7 px-0"
          onclick={() => (showCreate = false)}
        >
          <Icon name="x" size={14} />
        </button>
      </div>

      <div class="grid gap-4 sm:grid-cols-2">
        <div>
          <label class="label" for="key-name">Key Name</label>
          <input id="key-name" class="field" placeholder="e.g. CI Runner" bind:value={name} required />
        </div>
        <div>
          <label class="label" for="key-note">Note (optional)</label>
          <input id="key-note" class="field" placeholder="Owner or purpose" bind:value={note} />
        </div>

        <div class="sm:col-span-2">
          <Toggle
            bind:checked={restricted}
            label="Restrict allowed models"
            description="Limit this key to specific model IDs or prefixes"
          />
        </div>

        {#if restricted}
          <div class="sm:col-span-2">
            <label class="label" for="key-allow">Allowed Models (comma-separated)</label>
            <input
              id="key-allow"
              class="field font-mono"
              placeholder="openai/gpt-4o-mini, coding-primary"
              bind:value={allowCsv}
            />
          </div>
        {/if}

        <div class="sm:col-span-2">
          <Toggle
            bind:checked={limitEnabled}
            label="Enforce spend or token quota"
            description="Automatically block requests once the rolling budget is exhausted"
          />
        </div>

        {#if limitEnabled}
          <div class="grid gap-3 sm:col-span-2 sm:grid-cols-3">
            <div>
              <label class="label" for="lim-type">Budget Type</label>
              <select id="lim-type" class="field" bind:value={limitType}>
                <option value="usd">USD ($)</option>
                <option value="tokens">Tokens</option>
              </select>
            </div>
            <div>
              <label class="label" for="lim-val">Limit Value</label>
              <input
                id="lim-val"
                type="number"
                step="any"
                min="0"
                class="field font-mono tnum"
                bind:value={limitValue}
              />
            </div>
            <div>
              <label class="label" for="lim-reset">Reset Cadence</label>
              <select id="lim-reset" class="field" bind:value={limitReset}>
                <option value="daily">Daily</option>
                <option value="weekly">Weekly</option>
                <option value="monthly">Monthly</option>
                <option value="never">Never</option>
              </select>
            </div>
          </div>
        {/if}
      </div>

      <div class="flex justify-end gap-2 border-t border-border pt-3">
        <button type="button" class="btn btn-secondary btn-sm" onclick={() => (showCreate = false)}>
          Cancel
        </button>
        <button type="submit" class="btn btn-primary btn-sm" disabled={saving}>
          {saving ? 'Generating…' : 'Generate Key'}
        </button>
      </div>
    </form>
  {/if}

  <section class="sheet overflow-hidden">
    {#if loading}
      <div class="px-6 py-10 text-center text-sm text-subtle">Loading API keys…</div>
    {:else if keys.length === 0}
      <div class="px-6 py-12 text-center">
        <p class="text-sm font-medium text-ink">No client API keys issued</p>
        <p class="mt-1 text-xs text-subtle">
          Local loopback clients work without a key by default; issue keys for remote apps or team
          members.
        </p>
        <button type="button" class="btn btn-primary btn-sm mt-4" onclick={() => (showCreate = true)}>
          <Icon name="plus" size={14} />
          <span>Generate First Key</span>
        </button>
      </div>
    {:else}
      <div class="divide-y divide-border">
        {#each keys as k (k.id)}
          {@const ratio = Math.min(100, Math.round((k.limitStatus?.ratio ?? 0) * 100))}
          <div
            class="flex flex-col gap-3 px-4 py-4 sm:flex-row sm:items-center sm:justify-between"
            class:opacity-60={!k.isActive}
          >
            <div class="min-w-0 flex-1 space-y-1.5">
              <div class="flex flex-wrap items-center gap-2">
                <span class="text-sm font-semibold text-ink">{k.name || 'Unnamed Key'}</span>
                <StatusPill
                  status={!k.isActive
                    ? 'catalog'
                    : k.limitStatus?.blocked || k.limitStatus?.expired
                      ? 'degraded'
                      : 'operational'}
                  label={!k.isActive
                    ? 'Revoked'
                    : k.limitStatus?.blocked
                      ? 'Quota Reached'
                      : k.limitStatus?.expired
                        ? 'Expired'
                        : 'Active'}
                />
                {#if k.access?.restricted}
                  <span class="pill pill-accent">Scoped ({k.access.allow.length})</span>
                {/if}
              </div>

              <div class="flex flex-wrap items-center gap-2 font-mono text-xs text-ink-secondary">
                <span>{revealed[k.id] ? k.key : maskSecret(k.key)}</span>
                <button
                  type="button"
                  class="text-subtle hover:text-ink"
                  onclick={() => (revealed = { ...revealed, [k.id]: !revealed[k.id] })}
                  aria-label="Toggle key visibility"
                >
                  <Icon name={revealed[k.id] ? 'eye-off' : 'eye'} size={13} />
                </button>
                <button
                  type="button"
                  class="text-subtle hover:text-ink"
                  onclick={() => copy(k.key)}
                  aria-label="Copy key"
                >
                  <Icon name="copy" size={13} />
                </button>
              </div>

              {#if k.limit}
                <div class="max-w-xs space-y-1 pt-0.5">
                  <div class="flex items-center justify-between font-mono text-[11px] text-subtle tnum">
                    <span>
                      Used:
                      {k.limit.type === 'usd'
                        ? formatUsd(k.limitStatus?.used ?? 0)
                        : formatCompact(k.limitStatus?.used ?? 0)}
                      /
                      {k.limit.type === 'usd'
                        ? formatUsd(k.limit.value)
                        : formatCompact(k.limit.value)}
                    </span>
                    <span>{k.limit.reset}</span>
                  </div>
                  <div class="h-1.5 w-full overflow-hidden rounded-full bg-panel-subtle">
                    <div
                      class="h-full rounded-full"
                      class:bg-danger={ratio >= 95}
                      class:bg-warning={ratio >= 75 && ratio < 95}
                      class:bg-accent={ratio < 75}
                      style="width: {Math.max(2, ratio)}%;"
                    ></div>
                  </div>
                </div>
              {/if}

              <div class="text-[11px] text-subtle">
                Created {formatTimestamp(k.createdAt)}
                {#if k.note}
                  · {k.note}
                {/if}
              </div>
            </div>

            <div class="flex items-center gap-2">
              <button
                type="button"
                class="btn btn-secondary btn-sm"
                onclick={() => toggleKeyActive(k)}
              >
                {k.isActive ? 'Revoke' : 'Restore'}
              </button>
              <button
                type="button"
                class="btn btn-danger btn-sm"
                onclick={() => deleteKey(k)}
                aria-label="Delete API key"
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
