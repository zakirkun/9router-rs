<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { goto } from '$app/navigation';
  import { api, ApiError } from '$lib/api';
  import { theme } from '$lib/stores/theme.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let password = $state('');
  let showPassword = $state(false);
  let submitting = $state(false);
  let checking = $state(true);
  let errorMsg = $state<string | null>(null);
  let mustChangeNotice = $state(false);
  let lockoutSeconds = $state(0);
  let version = $state('');
  let timer: ReturnType<typeof setInterval> | null = null;

  function startCountdown(secs: number) {
    if (timer) clearInterval(timer);
    lockoutSeconds = Math.max(0, Math.ceil(secs));
    if (lockoutSeconds <= 0) return;
    timer = setInterval(() => {
      lockoutSeconds = Math.max(0, lockoutSeconds - 1);
      if (lockoutSeconds <= 0 && timer) {
        clearInterval(timer);
        timer = null;
      }
    }, 1000);
  }

  onDestroy(() => {
    if (timer) clearInterval(timer);
  });

  onMount(async () => {
    try {
      const [status, ver] = await Promise.all([
        api.authStatus(),
        api.version().catch(() => null)
      ]);
      if (ver) version = ver.currentVersion;
      if (!status.requireLogin || status.authenticated) {
        await goto('/dashboard', { replaceState: true });
        return;
      }
    } catch {
      // Allow manual attempt even if precheck failed
    } finally {
      checking = false;
    }
  });

  async function handleSubmit(e: SubmitEvent) {
    e.preventDefault();
    if (submitting || lockoutSeconds > 0) return;
    errorMsg = null;
    mustChangeNotice = false;
    submitting = true;
    try {
      const res = await api.login(password);
      if (res.success) {
        await goto('/dashboard', { replaceState: true });
      }
    } catch (err) {
      if (err instanceof ApiError) {
        errorMsg = err.message;
        if (err.status === 403 && err.body.mustChangePassword === true) {
          mustChangeNotice = true;
        }
        if (err.status === 429 && typeof err.body.retryAfter === 'number') {
          startCountdown(err.body.retryAfter);
        }
      } else {
        errorMsg = err instanceof Error ? err.message : 'Login failed';
      }
    } finally {
      submitting = false;
    }
  }
</script>

<div class="relative flex min-h-screen flex-col items-center justify-center bg-canvas px-4 py-10">
  <button
    type="button"
    onclick={() => theme.toggle()}
    class="absolute top-4 right-4 inline-flex h-9 w-9 items-center justify-center rounded-md border border-border bg-panel text-muted transition-colors hover:border-border-strong hover:text-ink"
    aria-label="Toggle color theme"
  >
    <Icon name={theme.mode === 'dark' ? 'sun' : 'moon'} size={16} />
  </button>

  <div class="w-full max-w-sm rounded-lg border border-border bg-panel p-6">
    <div class="flex items-center gap-3">
      <div class="flex h-9 w-9 items-center justify-center rounded-md bg-accent/15 font-mono text-sm font-semibold text-accent">
        9R
      </div>
      <div>
        <h1 class="text-base font-semibold text-ink">9Router Gateway</h1>
        <p class="text-xs text-muted">Sign in to manage providers, combos & keys</p>
      </div>
    </div>

    {#if checking}
      <div class="mt-6 space-y-3">
        <div class="h-9 w-full animate-pulse rounded-md bg-elevated"></div>
        <div class="h-9 w-full animate-pulse rounded-md bg-elevated"></div>
      </div>
    {:else}
      <form class="mt-6 space-y-4" onsubmit={handleSubmit}>
        <div>
          <label for="dashboard-password" class="mb-1.5 block text-xs font-medium text-muted">
            Dashboard password
          </label>
          <div class="relative">
            <input
              id="dashboard-password"
              type={showPassword ? 'text' : 'password'}
              bind:value={password}
              autocomplete="current-password"
              required
              disabled={submitting || lockoutSeconds > 0}
              placeholder="Enter password"
              class="w-full rounded-md border border-border bg-canvas py-2 pr-9 pl-3 text-sm text-ink placeholder:text-subtle focus:border-accent disabled:opacity-50"
            />
            <button
              type="button"
              onclick={() => (showPassword = !showPassword)}
              class="absolute top-1/2 right-2.5 -translate-y-1/2 text-subtle transition-colors hover:text-ink"
              aria-label={showPassword ? 'Hide password' : 'Show password'}
            >
              <Icon name={showPassword ? 'eye-off' : 'eye'} size={15} />
            </button>
          </div>
        </div>

        {#if errorMsg}
          <div
            class="rounded-md border px-3 py-2.5 text-xs leading-relaxed"
            class:border-warning={mustChangeNotice}
            class:text-warning={mustChangeNotice}
            class:border-danger={!mustChangeNotice}
            class:text-danger={!mustChangeNotice}
            role="alert"
          >
            <p>{errorMsg}</p>
            {#if lockoutSeconds > 0}
              <p class="mt-1 font-mono tabular-nums">
                Retry available in {lockoutSeconds}s
              </p>
            {/if}
          </div>
        {/if}

        <button
          type="submit"
          disabled={submitting || lockoutSeconds > 0 || !password}
          class="flex w-full items-center justify-center gap-2 rounded-md bg-accent px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-accent-hover disabled:cursor-not-allowed disabled:opacity-50"
        >
          <Icon name="lock" size={14} />
          {#if submitting}
            Signing in…
          {:else if lockoutSeconds > 0}
            Locked ({lockoutSeconds}s)
          {:else}
            Sign in
          {/if}
        </button>
      </form>
    {/if}

    <div class="mt-5 flex items-center justify-between border-t border-border pt-4 text-xs text-subtle">
      <span>Rust Gateway</span>
      {#if version}
        <span class="font-mono tabular-nums">v{version}</span>
      {/if}
    </div>
  </div>
</div>
