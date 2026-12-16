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
  let hasPassword = $state(false);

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
        customPrompt
      });
      toasts.success('Settings saved');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save settings');
    } finally {
      saving = false;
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
  {/if}
</div>
