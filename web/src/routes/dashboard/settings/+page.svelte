<script lang="ts">
  import { onMount } from 'svelte';
  import { api } from '$lib/api';
  import { toasts } from '$lib/stores/toast.svelte';

  let loading = $state(true);
  let saving = $state(false);

  // Settings form state
  let requireLogin = $state(true);
  let requireApiKey = $state(false);
  let ccFilterNaming = $state(true);
  let fallbackStrategy = $state('fill-first');
  let stickyRoundRobinLimit = $state(3);
  let comboStrategy = $state('priority');
  let comboStickyRoundRobinLimit = $state(3);
  let customPromptEnabled = $state(false);
  let customPrompt = $state('');
  let outboundProxyEnabled = $state(false);
  let outboundProxyUrl = $state('');
  let outboundNoProxy = $state('');
  let enableObservability = $state(false);
  let testingProxy = $state(false);
  let hasPassword = $state(false);

  // Database export/import state
  let dbPassword = $state('');
  let dbBusy = $state(false);

  // Password change state
  let currentPassword = $state('');
  let newPassword = $state('');
  let confirmPassword = $state('');
  let savingPassword = $state(false);

  async function load() {
    loading = true;
    try {
      const s = await api.getSettings();
      requireLogin = s.requireLogin !== false;
      requireApiKey = Boolean(s.requireApiKey);
      ccFilterNaming = s.ccFilterNaming !== false;
      fallbackStrategy = String(s.fallbackStrategy || 'fill-first');
      stickyRoundRobinLimit = Number(s.stickyRoundRobinLimit ?? 3);
      comboStrategy = String(s.comboStrategy || 'priority');
      comboStickyRoundRobinLimit = Number(s.comboStickyRoundRobinLimit ?? 3);
      customPromptEnabled = Boolean(s.customPromptEnabled);
      customPrompt = String(s.customPrompt || '');
      outboundProxyEnabled = Boolean(s.outboundProxyEnabled);
      outboundProxyUrl = String(s.outboundProxyUrl || '');
      outboundNoProxy = String(s.outboundNoProxy || '');
      enableObservability = Boolean(s.enableObservability);
      hasPassword = Boolean(s.hasPassword);
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load settings');
    } finally {
      loading = false;
    }
  }

  onMount(load);

  async function saveSettings(e: SubmitEvent) {
    e.preventDefault();
    if (saving) return;
    saving = true;
    try {
      await api.patchSettings({
        requireLogin,
        requireApiKey,
        ccFilterNaming,
        fallbackStrategy,
        stickyRoundRobinLimit: Math.max(1, Number(stickyRoundRobinLimit) || 3),
        comboStrategy,
        comboStickyRoundRobinLimit: Math.max(1, Number(comboStickyRoundRobinLimit) || 3),
        customPromptEnabled,
        customPrompt,
        outboundProxyEnabled,
        outboundProxyUrl: outboundProxyUrl.trim(),
        outboundNoProxy: outboundNoProxy.trim(),
        enableObservability
      });
      toasts.success('Settings saved');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save settings');
    } finally {
      saving = false;
    }
  }

  async function runOutboundProxyTest() {
    if (testingProxy || !outboundProxyUrl.trim()) return;
    testingProxy = true;
    try {
      const res = await api.testOutboundProxy(outboundProxyUrl.trim());
      if (res.ok) {
        toasts.success(`Proxy reachable (HTTP ${res.status}, ${res.elapsedMs ?? 0}ms)`);
      } else {
        toasts.error(res.error || `Proxy failed (HTTP ${res.status})`);
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Proxy test failed');
    } finally {
      testingProxy = false;
    }
  }

  async function handleExportDb() {
    if (dbBusy) return;
    dbBusy = true;
    try {
      const data = await api.exportDatabase(dbPassword);
      const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = `9router-backup-${new Date().toISOString().slice(0, 10)}.json`;
      a.click();
      URL.revokeObjectURL(url);
      toasts.success('Database exported');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Database export failed');
    } finally {
      dbBusy = false;
    }
  }

  async function handleImportDbFile(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    dbBusy = true;
    try {
      const text = await file.text();
      const payload = JSON.parse(text) as Record<string, unknown>;
      await api.importDatabase(dbPassword, payload);
      toasts.success('Database restored successfully');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Database import failed');
    } finally {
      input.value = '';
      dbBusy = false;
    }
  }

  async function savePassword(e: SubmitEvent) {
    e.preventDefault();
    if (savingPassword) return;
    if (newPassword.length < 4) {
      toasts.error('New password must be at least 4 characters');
      return;
    }
    if (newPassword !== confirmPassword) {
      toasts.error('New password confirmation does not match');
      return;
    }
    savingPassword = true;
    try {
      await api.patchSettings({
        currentPassword,
        newPassword
      });
      currentPassword = '';
      newPassword = '';
      confirmPassword = '';
      hasPassword = true;
      toasts.success('Dashboard password updated');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update password');
    } finally {
      savingPassword = false;
    }
  }
</script>

<div class="space-y-6">
  <div>
    <h1 class="text-xl font-semibold tracking-tight text-ink">Settings</h1>
    <p class="mt-0.5 text-sm text-muted">
      Authentication policy, account rotation strategy, custom prompt injection, and password management.
    </p>
  </div>

  {#if loading}
    <div class="space-y-3">
      <div class="h-40 animate-pulse rounded-lg bg-elevated"></div>
      <div class="h-40 animate-pulse rounded-lg bg-elevated"></div>
    </div>
  {:else}
    <form onsubmit={saveSettings} class="space-y-5">
      <!-- Security & Access -->
      <section class="rounded-lg border border-border bg-panel p-5">
        <h2 class="text-sm font-semibold text-ink">Access & Gateway Behavior</h2>
        <div class="mt-4 divide-y divide-border">
          <label class="flex cursor-pointer items-start justify-between gap-4 py-3 first:pt-0">
            <div>
              <div class="text-sm font-medium text-ink">Require dashboard login</div>
              <div class="text-xs text-muted">
                Protect management API routes and dashboard views with session cookie authentication.
              </div>
            </div>
            <input type="checkbox" bind:checked={requireLogin} class="mt-1 h-4 w-4 rounded" />
          </label>

          <label class="flex cursor-pointer items-start justify-between gap-4 py-3">
            <div>
              <div class="text-sm font-medium text-ink">Require API key for local requests</div>
              <div class="text-xs text-muted">
                Enforce client API keys even when requests originate from loopback (<code class="font-mono">127.0.0.1</code>). Remote requests always require a valid key.
              </div>
            </div>
            <input type="checkbox" bind:checked={requireApiKey} class="mt-1 h-4 w-4 rounded" />
          </label>

          <label class="flex cursor-pointer items-start justify-between gap-4 py-3 last:pb-0">
            <div>
              <div class="text-sm font-medium text-ink">Filter Claude Code naming probes</div>
              <div class="text-xs text-muted">
                Intercept synthetic Claude Code title/topic suggestion probes locally to avoid upstream token spend.
              </div>
            </div>
            <input type="checkbox" bind:checked={ccFilterNaming} class="mt-1 h-4 w-4 rounded" />
          </label>
        </div>
      </section>

      <!-- Routing & Rotation -->
      <section class="rounded-lg border border-border bg-panel p-5">
        <h2 class="text-sm font-semibold text-ink">Routing & Rotation</h2>
        <div class="mt-4 grid gap-4 sm:grid-cols-2">
          <div>
            <label for="fallback-strategy" class="mb-1 block text-xs font-medium text-muted">
              Account Selection Strategy
            </label>
            <select
              id="fallback-strategy"
              bind:value={fallbackStrategy}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            >
              <option value="fill-first">Fill-first (priority order)</option>
              <option value="round-robin">Sticky round-robin</option>
            </select>
          </div>

          <div>
            <label for="sticky-limit" class="mb-1 block text-xs font-medium text-muted">
              Account Sticky Request Limit
            </label>
            <input
              id="sticky-limit"
              type="number"
              min="1"
              max="1000"
              bind:value={stickyRoundRobinLimit}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink tabular-nums"
            />
          </div>

          <div>
            <label for="combo-strategy" class="mb-1 block text-xs font-medium text-muted">
              Combo Routing Strategy
            </label>
            <select
              id="combo-strategy"
              bind:value={comboStrategy}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            >
              <option value="priority">Priority failover</option>
              <option value="round-robin">Sticky round-robin across seats</option>
            </select>
          </div>

          <div>
            <label for="combo-sticky-limit" class="mb-1 block text-xs font-medium text-muted">
              Combo Sticky Request Limit
            </label>
            <input
              id="combo-sticky-limit"
              type="number"
              min="1"
              max="1000"
              bind:value={comboStickyRoundRobinLimit}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink tabular-nums"
            />
          </div>
        </div>
      </section>

      <!-- Global Outbound Proxy & Observability -->
      <section class="rounded-lg border border-border bg-panel p-5 space-y-4">
        <div class="flex items-center justify-between">
          <div>
            <h2 class="text-sm font-semibold text-ink">Global Outbound Proxy</h2>
            <p class="mt-0.5 text-xs text-muted">
              Route upstream provider requests through a global HTTP/HTTPS/SOCKS proxy (compatible with existing 9router SQLite settings).
            </p>
          </div>
          <input
            type="checkbox"
            bind:checked={outboundProxyEnabled}
            aria-label="Enable global outbound proxy"
            class="h-4 w-4 rounded"
          />
        </div>
        {#if outboundProxyEnabled}
          <div class="grid gap-3 sm:grid-cols-2">
            <div>
              <label for="global-proxy-url" class="mb-1 block text-xs font-medium text-muted">Proxy URL</label>
              <div class="flex gap-2">
                <input
                  id="global-proxy-url"
                  type="url"
                  bind:value={outboundProxyUrl}
                  placeholder="http://127.0.0.1:7890"
                  class="flex-1 rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
                />
                <button
                  type="button"
                  disabled={testingProxy || !outboundProxyUrl.trim()}
                  onclick={runOutboundProxyTest}
                  class="rounded-md border border-border bg-elevated px-3 py-2 text-xs font-medium text-ink hover:border-border-strong disabled:opacity-50"
                >
                  {testingProxy ? 'Testing…' : 'Test'}
                </button>
              </div>
            </div>
            <div>
              <label for="global-no-proxy" class="mb-1 block text-xs font-medium text-muted">No-Proxy Hosts</label>
              <input
                id="global-no-proxy"
                type="text"
                bind:value={outboundNoProxy}
                placeholder="localhost,127.0.0.1"
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
              />
            </div>
          </div>
        {/if}

        <div class="border-t border-border pt-3">
          <label class="flex cursor-pointer items-start justify-between gap-4">
            <div>
              <div class="text-sm font-medium text-ink">Store request metadata details</div>
              <div class="text-xs text-muted">
                Record request latency and provider metadata in the SQLite <code class="font-mono">requestDetails</code> table.
              </div>
            </div>
            <input type="checkbox" bind:checked={enableObservability} class="mt-1 h-4 w-4 rounded" />
          </label>
        </div>
      </section>

      <!-- Custom System Prompt -->
      <section class="rounded-lg border border-border bg-panel p-5">
        <div class="flex items-center justify-between">
          <div>
            <h2 class="text-sm font-semibold text-ink">Global Custom Prompt</h2>
            <p class="mt-0.5 text-xs text-muted">
              Optionally prepend system instructions across outgoing chat requests.
            </p>
          </div>
          <input
            type="checkbox"
            bind:checked={customPromptEnabled}
            aria-label="Enable global custom prompt"
            class="h-4 w-4 rounded"
          />
        </div>
        {#if customPromptEnabled}
          <textarea
            rows="4"
            bind:value={customPrompt}
            placeholder="System instructions to prepend…"
            class="mt-3 w-full rounded-md border border-border bg-canvas p-2.5 font-mono text-xs text-ink"
          ></textarea>
        {/if}
      </section>

      <div class="flex justify-end">
        <button
          type="submit"
          disabled={saving}
          class="rounded-md bg-accent px-4 py-2 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
        >
          {saving ? 'Saving…' : 'Save Settings'}
        </button>
      </div>
    </form>

    <!-- Password Rotation -->
    <form onsubmit={savePassword} class="rounded-lg border border-border bg-panel p-5">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 class="text-sm font-semibold text-ink">Dashboard Password</h2>
          <p class="mt-0.5 text-xs text-muted">
            {hasPassword
              ? 'Stored securely with bcrypt. Enter your current password to rotate it.'
              : 'Currently using the default password. Set a custom password before enabling remote access.'}
          </p>
        </div>
        {#if !hasPassword}
          <span class="rounded border border-warning/40 px-2 py-0.5 text-[11px] text-warning">
            Default password active
          </span>
        {/if}
      </div>

      <div class="mt-4 grid gap-3 sm:grid-cols-3">
        <div>
          <label for="pw-current" class="mb-1 block text-xs font-medium text-muted">
            Current Password
          </label>
          <input
            id="pw-current"
            type="password"
            required={hasPassword}
            bind:value={currentPassword}
            placeholder={hasPassword ? 'Current password' : 'Default: 123456'}
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>
        <div>
          <label for="pw-new" class="mb-1 block text-xs font-medium text-muted">
            New Password
          </label>
          <input
            id="pw-new"
            type="password"
            required
            minlength="4"
            bind:value={newPassword}
            placeholder="New password"
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>
        <div>
          <label for="pw-confirm" class="mb-1 block text-xs font-medium text-muted">
            Confirm New Password
          </label>
          <input
            id="pw-confirm"
            type="password"
            required
            minlength="4"
            bind:value={confirmPassword}
            placeholder="Repeat new password"
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>
      </div>

      <div class="mt-4 flex justify-end">
        <button
          type="submit"
          disabled={savingPassword}
          class="rounded-md border border-border-strong bg-elevated px-4 py-2 text-xs font-medium text-ink hover:bg-border disabled:opacity-50"
        >
          {savingPassword ? 'Updating…' : 'Update Password'}
        </button>
      </div>
    </form>

    <!-- Database Backup & Restore -->
    <section class="rounded-lg border border-border bg-panel p-5">
      <h2 class="text-sm font-semibold text-ink">Database Backup & Migration</h2>
      <p class="mt-0.5 text-xs text-muted">
        Export or restore a JSON snapshot compatible with both JS 9router and Rust ninerouter SQLite databases.
      </p>
      <div class="mt-4 flex flex-wrap items-end gap-3">
        <div class="min-w-56 flex-1">
          <label for="db-password" class="mb-1 block text-xs font-medium text-muted">
            Dashboard Password (required for export/import)
          </label>
          <input
            id="db-password"
            type="password"
            bind:value={dbPassword}
            placeholder={hasPassword ? 'Enter dashboard password' : 'Default: 123456'}
            class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
          />
        </div>
        <button
          type="button"
          disabled={dbBusy}
          onclick={handleExportDb}
          class="rounded-md border border-border-strong bg-elevated px-3.5 py-2 text-xs font-medium text-ink hover:bg-border disabled:opacity-50"
        >
          Export JSON
        </button>
        <label class="inline-flex cursor-pointer items-center rounded-md bg-accent px-3.5 py-2 text-xs font-medium text-white hover:bg-accent-hover">
          <span>Import JSON</span>
          <input
            type="file"
            accept="application/json,.json"
            disabled={dbBusy}
            onchange={handleImportDbFile}
            class="sr-only"
          />
        </label>
      </div>
    </section>
  {/if}
</div>
