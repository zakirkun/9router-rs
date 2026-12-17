<script lang="ts">
  import { goto } from '$app/navigation';
  import { onMount } from 'svelte';
  import { api, ApiError } from '$lib/api';
  import BrandMark from '$lib/components/BrandMark.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import LocaleMenu from '$lib/components/LocaleMenu.svelte';
  import { i18n } from '$lib/stores/i18n.svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { AuthStatus } from '$lib/types';

  let password = $state('');
  let showPassword = $state(false);
  let loading = $state(false);
  let checking = $state(true);
  let error = $state('');
  let lockoutSeconds = $state(0);
  let authStatus = $state<AuthStatus | null>(null);

  onMount(async () => {
    try {
      const status = await api.authStatus();
      authStatus = status;
      if (status.authenticated || !status.requireLogin) {
        await goto('/dashboard', { replaceState: true });
        return;
      }
    } catch {
      // Fall through to form
    } finally {
      checking = false;
    }
  });

  async function handleSubmit(e: SubmitEvent) {
    e.preventDefault();
    if (!password.trim() || loading) return;
    loading = true;
    error = '';
    lockoutSeconds = 0;

    try {
      const res = await api.login(password);
      if (res.mustChangePassword) {
        toasts.info('Signed in with the default password — rotate it in Settings.');
      } else {
        toasts.success('Signed in to 9Router');
      }
      await goto('/dashboard', { replaceState: true });
    } catch (err) {
      if (err instanceof ApiError) {
        error = err.message;
        const retryAfter = Number(err.body.retryAfter ?? 0);
        if (retryAfter > 0) lockoutSeconds = retryAfter;
      } else {
        error = 'Unable to reach 9Router gateway';
      }
    } finally {
      loading = false;
    }
  }
</script>

<svelte:head>
  <title>Sign In · 9Router</title>
</svelte:head>

<div class="flex min-h-screen flex-col bg-canvas text-ink">
  <header class="border-b border-border bg-rail">
    <div class="mx-auto flex h-14 max-w-5xl items-center justify-between px-4 sm:px-6">
      <a href="/" class="flex items-center gap-2.5">
        <BrandMark size={26} />
        <span class="text-sm font-semibold tracking-tight text-ink">9Router</span>
      </a>
      <div class="flex items-center gap-2">
        <a href="/" class="btn btn-secondary btn-sm h-8">
          <Icon name="radio" size={13} class="text-accent" />
          <span>{i18n.t('nav.publicStatus')}</span>
        </a>
        <LocaleMenu />
        <button
          type="button"
          class="btn btn-secondary btn-sm h-8 w-8 px-0"
          onclick={() => theme.toggle()}
          aria-label="Toggle color theme"
        >
          <Icon name={theme.mode === 'dark' ? 'sun' : 'moon'} size={15} />
        </button>
      </div>
    </div>
  </header>

  <main class="flex flex-1 items-center justify-center px-4 py-10">
    <div class="w-full max-w-sm">
      <div class="sheet overflow-hidden">
        <div class="border-b border-border bg-rail/60 px-6 py-5">
          <div class="flex items-center gap-3">
            <BrandMark size={34} />
            <div>
              <h1 class="text-base font-semibold tracking-tight text-ink">Operator Sign In</h1>
              <p class="text-xs text-subtle">Authenticate to manage providers, combos &amp; keys</p>
            </div>
          </div>
        </div>

        <div class="p-6">
          {#if checking}
            <div class="flex items-center justify-center gap-2 py-8 text-sm text-subtle">
              <span
                class="h-4 w-4 animate-spin rounded-full border-2 border-accent border-t-transparent"
              ></span>
              <span>Checking session…</span>
            </div>
          {:else}
            <form class="space-y-4" onsubmit={handleSubmit}>
              <div>
                <label class="label" for="login-password">Dashboard Password</label>
                <div class="relative">
                  <input
                    id="login-password"
                    type={showPassword ? 'text' : 'password'}
                    class="field pr-10"
                    placeholder="Enter administrator password"
                    autocomplete="current-password"
                    bind:value={password}
                    required
                  />
                  <button
                    type="button"
                    class="absolute top-1/2 right-2.5 -translate-y-1/2 text-subtle transition-colors hover:text-ink"
                    onclick={() => (showPassword = !showPassword)}
                    aria-label={showPassword ? 'Hide password' : 'Show password'}
                  >
                    <Icon name={showPassword ? 'eye-off' : 'eye'} size={15} />
                  </button>
                </div>
              </div>

              {#if error}
                <div
                  role="alert"
                  class="flex items-start gap-2 rounded-lg border border-danger/35 bg-danger-soft px-3 py-2.5 text-xs text-danger"
                >
                  <Icon name="alert" size={14} class="mt-0.5 shrink-0" />
                  <div>
                    <p>{error}</p>
                    {#if lockoutSeconds > 0}
                      <p class="mt-1 font-mono opacity-85 tnum">
                        Try again in {lockoutSeconds}s
                      </p>
                    {/if}
                  </div>
                </div>
              {/if}

              <button
                type="submit"
                class="btn btn-primary w-full py-2.5"
                disabled={loading || !password.trim()}
              >
                <Icon name="lock" size={14} />
                <span>{loading ? 'Signing in…' : i18n.t('nav.signIn')}</span>
              </button>
            </form>

            {#if authStatus && !authStatus.hasPassword}
              <div class="mt-4 rounded-lg border border-border bg-panel-subtle px-3 py-2.5 text-xs text-subtle">
                First-time setup uses <code class="font-mono font-semibold text-ink">123456</code>
                (or <code class="font-mono text-ink">INITIAL_PASSWORD</code>) on loopback. Change it
                in <strong class="text-ink">Settings</strong> before exposing remotely.
              </div>
            {/if}
          {/if}
        </div>
      </div>

      <p class="mt-4 text-center text-xs text-subtle">
        Looking for live uptime &amp; routable models?
        <a href="/" class="font-medium text-accent hover:underline">View Public Model Status</a>
      </p>
    </div>
  </main>
</div>
