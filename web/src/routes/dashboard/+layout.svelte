<script lang="ts">
  import { onMount } from 'svelte';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { api } from '$lib/api';
  import type { AuthStatus } from '$lib/types';
  import { theme } from '$lib/stores/theme.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon, { type IconName } from '$lib/components/Icon.svelte';

  let { children } = $props();

  const navItems: { href: string; label: string; icon: IconName }[] = [
    { href: '/dashboard', label: 'Overview', icon: 'overview' },
    { href: '/dashboard/providers', label: 'Providers', icon: 'server' },
    { href: '/dashboard/combos', label: 'Combos', icon: 'layers' },
    { href: '/dashboard/keys', label: 'API Keys', icon: 'key' },
    { href: '/dashboard/models', label: 'Models & Aliases', icon: 'cpu' },
    { href: '/dashboard/translator', label: 'Translator', icon: 'search' },
    { href: '/dashboard/usage', label: 'Usage', icon: 'activity' },
    { href: '/dashboard/settings', label: 'Settings', icon: 'settings' }
  ];

  let auth = $state<AuthStatus | null>(null);
  let version = $state('');
  let healthy = $state<boolean | null>(null);
  let ready = $state(false);
  let mobileNavOpen = $state(false);

  function isActive(href: string): boolean {
    const pathname = page.url.pathname;
    if (href === '/dashboard') {
      return pathname === '/dashboard' || pathname === '/dashboard/';
    }
    return pathname === href || pathname.startsWith(`${href}/`);
  }

  onMount(async () => {
    try {
      const [status, ver, health] = await Promise.all([
        api.authStatus(),
        api.version().catch(() => null),
        api.health().catch(() => ({ ok: false }))
      ]);
      auth = status;
      if (ver) version = ver.currentVersion;
      healthy = health.ok;

      if (status.requireLogin && !status.authenticated) {
        await goto('/login', { replaceState: true });
        return;
      }
      ready = true;
    } catch {
      await goto('/login', { replaceState: true });
    }
  });

  async function handleLogout() {
    try {
      await api.logout();
      toasts.info('Signed out');
      await goto('/login', { replaceState: true });
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Logout failed');
    }
  }
</script>

{#if !ready}
  <div class="flex min-h-screen items-center justify-center bg-canvas">
    <div class="flex items-center gap-2.5 text-sm text-muted">
      <span class="h-2 w-2 animate-pulse rounded-full bg-accent"></span>
      <span>Loading dashboard…</span>
    </div>
  </div>
{:else}
  <div class="flex min-h-screen bg-canvas text-ink">
    <!-- Mobile backdrop -->
    {#if mobileNavOpen}
      <button
        type="button"
        class="fixed inset-0 z-30 bg-black/50 lg:hidden"
        onclick={() => (mobileNavOpen = false)}
        aria-label="Close navigation menu"
      ></button>
    {/if}

    <!-- Sidebar -->
    <aside
      class="fixed inset-y-0 left-0 z-40 flex w-56 flex-col border-r border-border bg-panel transition-transform duration-150 lg:static lg:translate-x-0"
      class:translate-x-0={mobileNavOpen}
      class:-translate-x-full={!mobileNavOpen}
    >
      <div class="flex h-14 items-center justify-between border-b border-border px-4">
        <a href="/dashboard" class="flex items-center gap-2.5">
          <span class="flex h-7 w-7 items-center justify-center rounded-md bg-accent/15 font-mono text-xs font-semibold text-accent">
            9R
          </span>
          <span class="text-sm font-semibold tracking-tight text-ink">9Router</span>
        </a>
        <button
          type="button"
          class="text-muted hover:text-ink lg:hidden"
          onclick={() => (mobileNavOpen = false)}
          aria-label="Close menu"
        >
          <Icon name="x" size={16} />
        </button>
      </div>

      <nav class="flex-1 space-y-0.5 p-2.5" aria-label="Primary navigation">
        {#each navItems as item (item.href)}
          {@const active = isActive(item.href)}
          <a
            href={item.href}
            onclick={() => (mobileNavOpen = false)}
            class="flex items-center gap-2.5 rounded-md px-2.5 py-2 text-sm font-medium transition-colors"
            class:bg-elevated={active}
            class:text-ink={active}
            class:text-muted={!active}
            class:hover:bg-elevated={!active}
            class:hover:text-ink={!active}
            aria-current={active ? 'page' : undefined}
          >
            <span class:text-accent={active} class:text-subtle={!active}>
              <Icon name={item.icon} size={15} />
            </span>
            <span>{item.label}</span>
          </a>
        {/each}
      </nav>

      <div class="border-t border-border p-3 text-xs text-subtle">
        <div class="flex items-center justify-between">
          <span class="inline-flex items-center gap-1.5">
            <span
              class="h-2 w-2 rounded-full"
              class:bg-success={healthy === true}
              class:bg-danger={healthy === false}
              class:bg-subtle={healthy === null}
            ></span>
            <span>{healthy ? 'Gateway online' : 'Checking…'}</span>
          </span>
          {#if version}
            <span class="font-mono tabular-nums">v{version}</span>
          {/if}
        </div>
      </div>
    </aside>

    <!-- Main column -->
    <div class="flex min-w-0 flex-1 flex-col">
      <header class="sticky top-0 z-20 flex h-14 items-center justify-between border-b border-border bg-panel/95 px-4 backdrop-blur-sm lg:px-6">
        <div class="flex items-center gap-3">
          <button
            type="button"
            class="inline-flex h-8 w-8 items-center justify-center rounded-md border border-border text-muted hover:text-ink lg:hidden"
            onclick={() => (mobileNavOpen = true)}
            aria-label="Open navigation menu"
          >
            <Icon name="menu" size={16} />
          </button>
          <span class="text-sm font-medium text-muted">
            {navItems.find((n) => isActive(n.href))?.label ?? 'Dashboard'}
          </span>
        </div>

        <div class="flex items-center gap-2">
          {#if auth && !auth.requireLogin}
            <span class="hidden items-center gap-1.5 rounded-md border border-border bg-elevated px-2.5 py-1 text-xs text-muted sm:inline-flex">
              <Icon name="shield" size={12} />
              <span>Auth disabled</span>
            </span>
          {/if}

          <button
            type="button"
            onclick={() => theme.toggle()}
            class="inline-flex h-8 w-8 items-center justify-center rounded-md border border-border text-muted transition-colors hover:border-border-strong hover:text-ink"
            aria-label="Toggle theme"
            title={theme.mode === 'dark' ? 'Switch to light mode' : 'Switch to dark mode'}
          >
            <Icon name={theme.mode === 'dark' ? 'sun' : 'moon'} size={15} />
          </button>

          {#if auth?.authenticated}
            <button
              type="button"
              onclick={handleLogout}
              class="inline-flex h-8 items-center gap-1.5 rounded-md border border-border px-2.5 text-xs font-medium text-muted transition-colors hover:border-border-strong hover:text-ink"
            >
              <Icon name="logout" size={14} />
              <span class="hidden sm:inline">Sign out</span>
            </button>
          {/if}
        </div>
      </header>

      <main class="mx-auto w-full max-w-6xl flex-1 p-4 lg:p-6">
        {@render children()}
      </main>
    </div>
  </div>
{/if}
