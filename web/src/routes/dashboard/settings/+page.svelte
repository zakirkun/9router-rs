<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import Toggle from '$lib/components/Toggle.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { GatewaySettings } from '$lib/types';

  let loading = $state(true);
  let saving = $state(false);
  let settings = $state<GatewaySettings>({});

  // Bound settings state
  let requireLogin = $state(true);
  let requireApiKey = $state(false);
  let fallbackStrategy = $state('fill-first');
  let stickyRoundRobinLimit = $state(3);
  let comboStrategy = $state('fallback');
  let ccFilterNaming = $state(false);
  let capacityAdapterEnabled = $state(false);
  let enableObservability = $state(false);
  let observabilityMaxRecords = $state(1000);
  let enableRequestLogs = $state(false);
  let customPromptEnabled = $state(false);
  let customPrompt = $state('');
  let outboundProxyEnabled = $state(false);
  let outboundProxyUrl = $state('');
  let outboundNoProxy = $state('');
  let testingProxy = $state(false);

  // Password rotation
  let currentPassword = $state('');
  let newPassword = $state('');
  let changingPassword = $state(false);

  // Database export / import
  let dbPassword = $state('');
  let dbBusy = $state(false);
  let importJson = $state('');

  async function load() {
    loading = true;
    try {
      const s = await api.getSettings();
      settings = s;
      requireLogin = s.requireLogin ?? true;
      requireApiKey = s.requireApiKey ?? false;
      fallbackStrategy = String(s.fallbackStrategy ?? 'fill-first');
      stickyRoundRobinLimit = Number(s.stickyRoundRobinLimit ?? 3);
      comboStrategy = String(s.comboStrategy ?? 'fallback');
      ccFilterNaming = Boolean(s.ccFilterNaming);
      capacityAdapterEnabled = Boolean(s.capacityAdapterEnabled);
      enableObservability = Boolean(s.enableObservability);
      observabilityMaxRecords = Number(s.observabilityMaxRecords ?? 1000);
      enableRequestLogs = Boolean(s.enableRequestLogs);
      customPromptEnabled = Boolean(s.customPromptEnabled);
      customPrompt = String(s.customPrompt ?? '');
      outboundProxyEnabled = Boolean(s.outboundProxyEnabled);
      outboundProxyUrl = String(s.outboundProxyUrl ?? '');
      outboundNoProxy = String(s.outboundNoProxy ?? '');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load settings');
    } finally {
      loading = false;
    }
  }

  async function saveSettings(e: SubmitEvent) {
    e.preventDefault();
    saving = true;
    try {
      await api.patchSettings({
        requireLogin,
        requireApiKey,
        fallbackStrategy,
        stickyRoundRobinLimit: Number(stickyRoundRobinLimit) || 3,
        comboStrategy,
        ccFilterNaming,
        capacityAdapterEnabled,
        enableObservability,
        observabilityMaxRecords: Number(observabilityMaxRecords) || 1000,
        enableRequestLogs,
        customPromptEnabled,
        customPrompt,
        outboundProxyEnabled,
        outboundProxyUrl: outboundProxyUrl.trim(),
        outboundNoProxy: outboundNoProxy.trim()
      });
      toasts.success('Gateway settings saved');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save settings');
    } finally {
      saving = false;
    }
  }

  async function testGlobalProxy() {
    if (!outboundProxyUrl.trim()) return;
    testingProxy = true;
    try {
      const res = await api.testOutboundProxy(outboundProxyUrl.trim());
      if (res.ok) {
        toasts.success(
          `Outbound proxy reachable (HTTP ${res.status}${res.elapsedMs ? ` · ${res.elapsedMs}ms` : ''})`
        );
      } else {
        toasts.error(res.error || `Proxy test failed (${res.status})`);
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Proxy test failed');
    } finally {
      testingProxy = false;
    }
  }

  async function rotatePassword(e: SubmitEvent) {
    e.preventDefault();
    if (!newPassword.trim()) return;
    changingPassword = true;
    try {
      await api.patchSettings({
        currentPassword: currentPassword || undefined,
        newPassword: newPassword.trim()
      });
      toasts.success('Dashboard password updated');
      currentPassword = '';
      newPassword = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update password');
    } finally {
      changingPassword = false;
    }
  }

  async function exportDb() {
    if (!dbPassword.trim()) {
      toasts.error('Enter your dashboard password to export the database');
      return;
    }
    dbBusy = true;
    try {
      const dump = await api.exportDatabase(dbPassword);
      const blob = new Blob([JSON.stringify(dump, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `9router-backup-${new Date().toISOString().slice(0, 10)}.json`;
      a.click();
      URL.revokeObjectURL(url);
      toasts.success('Database backup downloaded');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Export failed');
    } finally {
      dbBusy = false;
    }
  }

  async function importDb(e: SubmitEvent) {
    e.preventDefault();
    if (!dbPassword.trim() || !importJson.trim()) return;
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(importJson) as Record<string, unknown>;
    } catch {
      toasts.error('Invalid backup JSON');
      return;
    }
    dbBusy = true;
    try {
      await api.importDatabase(dbPassword, parsed);
      toasts.success('Database backup imported cleanly');
      importJson = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Import failed');
    } finally {
      dbBusy = false;
    }
  }

  onMount(load);
</script>

<svelte:head>
  <title>Settings · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Gateway Settings</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Configure routing policies, authentication gates, outbound proxy, observability, and SQLite
        backups.
      </p>
    </div>
    <button type="button" class="btn btn-secondary btn-sm" disabled={loading} onclick={load}>
      <Icon name="refresh" size={14} class={loading ? 'animate-spin' : ''} />
      <span>Reload</span>
    </button>
  </div>

  {#if loading}
    <div class="sheet p-10 text-center text-sm text-subtle">Loading settings…</div>
  {:else}
    <form class="space-y-5" onsubmit={saveSettings}>
      <!-- Access & Routing -->
      <section class="sheet overflow-hidden">
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Access &amp; Routing Policy</h2>
        </div>
        <div class="grid gap-4 p-5 sm:grid-cols-2">
          <Toggle
            bind:checked={requireLogin}
            label="Require dashboard sign-in"
            description="Gate /dashboard and management APIs behind session JWT authentication"
          />
          <Toggle
            bind:checked={requireApiKey}
            label="Require API key on local requests"
            description="Enforce Bearer API keys even on loopback /v1/* calls"
          />
          <Toggle
            bind:checked={capacityAdapterEnabled}
            label="Capacity adapter"
            description="Adaptively weight provider seats based on rolling throughput & 429 pressure"
          />
          <Toggle
            bind:checked={ccFilterNaming}
            label="Claude filter naming"
            description="Normalize Claude-specific model aliases when serving Anthropic clients"
          />

          <div>
            <label class="label" for="set-fallback">Account Fallback Strategy</label>
            <select id="set-fallback" class="field" bind:value={fallbackStrategy}>
              <option value="fill-first">Fill-First (priority order)</option>
              <option value="round-robin">Round-Robin (balanced rotation)</option>
            </select>
          </div>
          <div>
            <label class="label" for="set-rr">Sticky Round-Robin Limit</label>
            <input
              id="set-rr"
              type="number"
              min="1"
              class="field font-mono tnum"
              bind:value={stickyRoundRobinLimit}
            />
          </div>
          <div class="sm:col-span-2">
            <label class="label" for="set-combo">Default Combo Strategy</label>
            <select id="set-combo" class="field" bind:value={comboStrategy}>
              <option value="fallback">Fallback (try in order on failure)</option>
              <option value="round-robin">Round-Robin (rotate targets)</option>
              <option value="smart">Smart (complexity-aware routing)</option>
              <option value="fusion">Fusion (parallel fan-out synthesis)</option>
            </select>
          </div>
        </div>
      </section>

      <!-- Outbound Proxy -->
      <section class="sheet overflow-hidden">
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Global Outbound Proxy</h2>
        </div>
        <div class="space-y-4 p-5">
          <Toggle
            bind:checked={outboundProxyEnabled}
            label="Route upstream provider calls through global proxy"
            description="Supports HTTP, HTTPS, and SOCKS5 proxies with hot-reload into reqwest pools"
          />
          <div class="grid gap-4 sm:grid-cols-2">
            <div>
              <label class="label" for="set-proxy-url">Proxy URL</label>
              <div class="flex gap-2">
                <input
                  id="set-proxy-url"
                  class="field font-mono"
                  placeholder="http://127.0.0.1:7890"
                  bind:value={outboundProxyUrl}
                />
                <button
                  type="button"
                  class="btn btn-secondary shrink-0"
                  disabled={testingProxy || !outboundProxyUrl.trim()}
                  onclick={testGlobalProxy}
                >
                  {testingProxy ? 'Testing…' : 'Test'}
                </button>
              </div>
            </div>
            <div>
              <label class="label" for="set-no-proxy">NO_PROXY bypass list</label>
              <input
                id="set-no-proxy"
                class="field font-mono"
                placeholder="localhost,127.0.0.1,.internal"
                bind:value={outboundNoProxy}
              />
            </div>
          </div>
        </div>
      </section>

      <!-- Observability & Custom Prompt -->
      <section class="sheet overflow-hidden">
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Observability &amp; System Prompt</h2>
        </div>
        <div class="space-y-4 p-5">
          <div class="grid gap-4 sm:grid-cols-2">
            <Toggle
              bind:checked={enableObservability}
              label="Capture request details in SQLite"
              description="Stores sanitized routing metadata visible in Usage → Request Details"
            />
            <Toggle
              bind:checked={enableRequestLogs}
              label="Structured request logs"
              description="Emit verbose tracing spans for upstream requests"
            />
          </div>
          {#if enableObservability}
            <div class="max-w-xs">
              <label class="label" for="set-obs-max">Max retained observability rows</label>
              <input
                id="set-obs-max"
                type="number"
                min="10"
                class="field font-mono tnum"
                bind:value={observabilityMaxRecords}
              />
            </div>
          {/if}

          <Toggle
            bind:checked={customPromptEnabled}
            label="Inject global custom system prompt"
            description="Prepends custom instructions across proxied chat completions"
          />
          {#if customPromptEnabled}
            <div>
              <label class="label" for="set-prompt">System Prompt Text</label>
              <textarea
                id="set-prompt"
                rows="3"
                class="field font-mono text-xs"
                bind:value={customPrompt}
              ></textarea>
            </div>
          {/if}
        </div>
      </section>

      <div class="flex justify-end">
        <button type="submit" class="btn btn-primary" disabled={saving}>
          <Icon name="check" size={14} />
          <span>{saving ? 'Saving…' : 'Save All Settings'}</span>
        </button>
      </div>
    </form>

    <!-- Security & Backup Band -->
    <div class="grid gap-5 lg:grid-cols-2">
      <form class="sheet overflow-hidden" onsubmit={rotatePassword}>
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Rotate Dashboard Password</h2>
        </div>
        <div class="space-y-3 p-5">
          {#if settings.hasPassword}
            <div>
              <label class="label" for="pwd-cur">Current Password</label>
              <input
                id="pwd-cur"
                type="password"
                class="field"
                autocomplete="current-password"
                bind:value={currentPassword}
                required
              />
            </div>
          {/if}
          <div>
            <label class="label" for="pwd-new">New Password</label>
            <input
              id="pwd-new"
              type="password"
              class="field"
              autocomplete="new-password"
              placeholder="Minimum 6 characters"
              bind:value={newPassword}
              required
            />
          </div>
          <div class="pt-1">
            <button
              type="submit"
              class="btn btn-secondary btn-sm"
              disabled={changingPassword || !newPassword.trim()}
            >
              <Icon name="lock" size={13} />
              <span>{changingPassword ? 'Updating…' : 'Update Password'}</span>
            </button>
          </div>
        </div>
      </form>

      <section class="sheet overflow-hidden">
        <div class="border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">Database Backup &amp; Restore</h2>
        </div>
        <div class="space-y-3 p-5">
          <div>
            <label class="label" for="db-pwd">Confirm Dashboard Password</label>
            <div class="flex gap-2">
              <input
                id="db-pwd"
                type="password"
                class="field"
                placeholder="Required for export/import"
                bind:value={dbPassword}
              />
              <button
                type="button"
                class="btn btn-secondary shrink-0"
                disabled={dbBusy || !dbPassword.trim()}
                onclick={exportDb}
              >
                <Icon name="download" size={13} />
                <span>Export</span>
              </button>
            </div>
          </div>

          <form class="space-y-2" onsubmit={importDb}>
            <label class="label" for="db-import">Restore JSON Snapshot</label>
            <textarea
              id="db-import"
              rows="3"
              class="field font-mono text-xs"
              placeholder="Paste exported 9router JSON backup"
              bind:value={importJson}
            ></textarea>
            <button
              type="submit"
              class="btn btn-danger btn-sm"
              disabled={dbBusy || !dbPassword.trim() || !importJson.trim()}
            >
              <Icon name="upload" size={13} />
              <span>{dbBusy ? 'Working…' : 'Import Snapshot'}</span>
            </button>
          </form>
        </div>
      </section>
    </div>
  {/if}
</div>
