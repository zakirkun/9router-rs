<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/stores';
  import { onMount, onDestroy } from 'svelte';
  import { api } from '$lib/api';
  import BrandMark from '$lib/components/BrandMark.svelte';
  import Icon, { type IconName } from '$lib/components/Icon.svelte';
  import LocaleMenu from '$lib/components/LocaleMenu.svelte';
  import { commandPalette } from '$lib/stores/command.svelte';
  import { i18n } from '$lib/stores/i18n.svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { AuthStatus, VersionInfo } from '$lib/types';

  let { children } = $props();

  let mobileOpen = $state(false);
  let ready = $state(false);
  let auth = $state<AuthStatus | null>(null);
  let version = $state<VersionInfo | null>(null);
  let sseState = $state<'connecting' | 'live' | 'offline'>('connecting');
  let sseSource: EventSource | null = null;

  interface NavItem {
    href: string;
    labelKey: string;
    icon: IconName;
  }

  interface NavGroup {
    groupKey: string;
    items: NavItem[];
  }

  const navGroups: NavGroup[] = [
    {
      groupKey: 'nav.group.monitor',
      items: [
        { href: '/dashboard', labelKey: 'nav.overview', icon: 'overview' },
        { href: '/dashboard/usage', labelKey: 'nav.usage', icon: 'bar-chart' }
      ]
    },
    {
      groupKey: 'nav.group.routing',
      items: [
        { href: '/dashboard/providers', labelKey: 'nav.providers', icon: 'server' },
        { href: '/dashboard/combos', labelKey: 'nav.combos', icon: 'layers' },
        { href: '/dashboard/models', labelKey: 'nav.models', icon: 'cpu' }
      ]
    },
    {
      groupKey: 'nav.group.tools',
      items: [
        { href: '/dashboard/translator', labelKey: 'nav.translator', icon: 'code' },
        { href: '/dashboard/keys', labelKey: 'nav.keys', icon: 'key' },
        { href: '/dashboard/settings', labelKey: 'nav.settings', icon: 'settings' }
      ]
    }
  ];

  function isActive(href: string, pathname: string): boolean {
    if (href === '/dashboard') return pathname === '/dashboard' || pathname === '/dashboard/';
    return pathname === href || pathname.startsWith(`${href}/`);
  }

  let currentPageTitle = $derived.by(() => {
    const p = $page.url.pathname;
    for (const g of navGroups) {
      for (const item of g.items) {
        if (isActive(item.href, p)) return i18n.t(item.labelKey);
      }
    }
    return i18n.t('nav.overview');
  });

  function connectSse() {
    if (typeof EventSource === 'undefined') {
      sseState = 'offline';
      return;
    }
    try {
      sseSource = new EventSource('/api/usage/stream', { withCredentials: true });
      sseSource.onopen = () => {
        sseState = 'live';
      };
      sseSource.onmessage = () => {
        sseState = 'live';
      };
      sseSource.onerror = () => {
        sseState = 'offline';
      };
    } catch {
      sseState = 'offline';
    }
  }

  onMount(async () => {
    try {
      const status = await api.authStatus();
      auth = status;
      if (status.requireLogin && !status.authenticated) {
        await goto('/login', { replaceState: true });
        return;
      }
      ready = true;
      connectSse();
      void api
        .version()
        .then((ver) => {
          version = ver;
        })
        .catch(() => null);
    } catch {
      await goto('/login', { replaceState: true });
    }
  });

  onDestroy(() => {
    if (sseSource) {
      sseSource.close();
      sseSource = null;
    }
  });

  async function handleLogout() {
    try {
      await api.logout();
      toasts.info('Signed out');
    } catch {
      // Ignore
    }
    await goto('/login', { replaceState: true });
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && mobileOpen) mobileOpen = false;
  }
</script>

<svelte:window onkeydown={handleWindowKeydown} />

{#if !ready}
  <div class="flex min-h-screen items-center justify-center bg-canvas text-subtle">
    <div class="flex items-center gap-2.5 text-sm">
      <span
        class="h-4 w-4 animate-spin rounded-full border-2 border-accent border-t-transparent"
      ></span>
      <span>Loading 9Router console…</span>
    </div>
  </div>
{:else}
  <div class="flex min-h-screen bg-canvas text-ink">
    {#if mobileOpen}
      <button
        type="button"
        class="fixed inset-0 z-30 bg-black/50 lg:hidden"
        aria-label="Close navigation menu"
        onclick={() => (mobileOpen = false)}
      ></button>
    {/if}

    <!-- Committed structural navigation rail -->
    <aside
      class="fixed inset-y-0 left-0 z-40 flex w-60 flex-col border-r border-border bg-rail transition-transform duration-200 lg:static lg:visible lg:pointer-events-auto lg:translate-x-0"
      class:-translate-x-full={!mobileOpen}
      class:invisible={!mobileOpen}
      class:pointer-events-none={!mobileOpen}
      class:translate-x-0={mobileOpen}
    >
      <div class="flex h-14 items-center justify-between border-b border-border px-4">
        <a href="/dashboard" class="flex items-center gap-2.5">
          <BrandMark size={26} />
          <div class="leading-tight">
            <div class="text-sm font-semibold tracking-tight text-ink">9Router</div>
            <div class="font-mono text-[10px] text-subtle">
              {version ? `v${version.currentVersion}` : 'Rust Gateway'}
            </div>
          </div>
        </a>
        <button
          type="button"
          class="btn btn-ghost btn-sm h-7 w-7 px-0 lg:hidden"
          onclick={() => (mobileOpen = false)}
          aria-label="Close menu"
        >
          <Icon name="x" size={16} />
        </button>
      </div>

      <nav class="flex-1 space-y-5 overflow-y-auto px-3 py-4" aria-label="Dashboard navigation">
        {#each navGroups as group (group.groupKey)}
          <div>
            <div
              class="mb-1.5 px-2.5 text-[11px] font-semibold tracking-wide text-subtle uppercase"
            >
              {i18n.t(group.groupKey)}
            </div>
            <div class="space-y-0.5">
              {#each group.items as item (item.href)}
                {@const active = isActive(item.href, $page.url.pathname)}
                <a
                  href={item.href}
                  onclick={() => (mobileOpen = false)}
                  class="flex items-center gap-2.5 rounded-lg px-2.5 py-2 text-[13px] font-medium transition-colors"
                  class:bg-panel={active}
                  class:text-accent={active}
                  class:border={active}
                  class:border-border={active}
                  class:text-ink-secondary={!active}
                  class:hover:bg-panel-subtle={!active}
                  class:hover:text-ink={!active}
                >
                  <Icon name={item.icon} size={15} />
                  <span class="truncate">{i18n.t(item.labelKey)}</span>
                </a>
              {/each}
            </div>
          </div>
        {/each}
      </nav>

      <div class="border-t border-border p-3">
        <a
          href="/"
          class="flex items-center justify-between rounded-lg border border-border bg-panel px-3 py-2 text-xs font-medium text-ink transition-colors hover:border-border-strong"
        >
          <span class="flex items-center gap-2">
            <span class="h-2 w-2 rounded-full bg-success signal-live"></span>
            <span>{i18n.t('nav.publicStatus')}</span>
          </span>
          <Icon name="external-link" size={12} class="text-subtle" />
        </a>
      </div>
    </aside>

    <!-- Primary workspace column -->
    <div class="flex min-w-0 flex-1 flex-col">
      <header
        class="sticky top-0 z-20 flex h-14 items-center justify-between gap-3 border-b border-border bg-rail/90 px-4 sm:px-6"
      >
        <div class="flex min-w-0 items-center gap-2.5">
          <button
            type="button"
            class="btn btn-secondary btn-sm h-8 w-8 px-0 lg:hidden"
            onclick={() => (mobileOpen = true)}
            aria-label="Open navigation menu"
          >
            <Icon name="menu" size={16} />
          </button>
          <span class="truncate text-sm font-semibold text-ink">{currentPageTitle}</span>
        </div>

        <div class="flex items-center gap-2">
          <!-- Command Palette Trigger -->
          <button
            type="button"
            class="btn btn-secondary btn-sm h-8 gap-2 px-2.5 text-subtle"
            onclick={() => commandPalette.open()}
            aria-label="Open command palette"
          >
            <Icon name="search" size={13} />
            <span class="hidden text-xs font-normal md:inline">Jump or search models…</span>
            <span class="kbd hidden sm:inline-flex">Ctrl K</span>
          </button>

          <!-- Live SSE Stream Status -->
          <div
            class="hidden items-center gap-1.5 rounded-md border border-border bg-panel px-2.5 py-1 text-[11px] font-medium sm:inline-flex"
            title="Live telemetry SSE stream (/api/usage/stream)"
          >
            <span
              class="h-1.5 w-1.5 rounded-full"
              class:bg-success={sseState === 'live'}
              class:signal-live={sseState === 'live'}
              class:bg-warning={sseState === 'connecting'}
              class:bg-subtle={sseState === 'offline'}
            ></span>
            <span class="text-subtle">
              {sseState === 'live'
                ? i18n.t('status.live')
                : sseState === 'connecting'
                  ? i18n.t('status.connecting')
                  : 'Offline'}
            </span>
          </div>

          <LocaleMenu />

          <button
            type="button"
            class="btn btn-secondary btn-sm h-8 w-8 px-0"
            onclick={() => theme.toggle()}
            aria-label="Toggle color theme"
            title={theme.mode === 'dark' ? 'Switch to Light Mode' : 'Switch to Dark Mode'}
          >
            <Icon name={theme.mode === 'dark' ? 'sun' : 'moon'} size={15} />
          </button>

          {#if auth?.requireLogin}
            <button
              type="button"
              class="btn btn-secondary btn-sm h-8 gap-1.5 px-2.5"
              onclick={handleLogout}
              title={i18n.t('nav.signOut')}
            >
              <Icon name="logout" size={14} />
              <span class="hidden sm:inline">{i18n.t('nav.signOut')}</span>
            </button>
          {/if}
        </div>
      </header>

      <main class="flex-1 p-4 sm:p-6">
        <div class="mx-auto max-w-6xl">
          {@render children()}
        </div>
      </main>
    </div>
  </div>
{/if}
