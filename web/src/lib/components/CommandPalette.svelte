<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/stores';
  import { tick } from 'svelte';
  import { api } from '$lib/api';
  import { commandPalette } from '$lib/stores/command.svelte';
  import { i18n } from '$lib/stores/i18n.svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { PublicModelItem } from '$lib/types';
  import Icon, { type IconName } from './Icon.svelte';

  interface CommandAction {
    id: string;
    group: string;
    title: string;
    subtitle?: string;
    icon: IconName;
    shortcut?: string;
    run: () => void | Promise<void>;
  }

  let query = $state('');
  let activeIndex = $state(0);
  let inputEl = $state<HTMLInputElement | null>(null);
  let cachedModels = $state<PublicModelItem[]>([]);
  let modelsLoaded = $state(false);

  async function ensureModels() {
    if (modelsLoaded) return;
    modelsLoaded = true;
    try {
      const res = await api.publicStatus();
      cachedModels = res.models ?? [];
    } catch {
      cachedModels = [];
    }
  }

  $effect(() => {
    if (commandPalette.isOpen) {
      query = commandPalette.initialQuery;
      activeIndex = 0;
      void ensureModels();
      void tick().then(() => inputEl?.focus());
    }
  });

  function isDashboard(): boolean {
    return $page.url.pathname.startsWith('/dashboard');
  }

  let baseActions = $derived.by<CommandAction[]>(() => [
    {
      id: 'nav-status',
      group: 'Navigate',
      title: i18n.t('nav.publicStatus'),
      subtitle: '/ — Live public model availability & snippets',
      icon: 'radio',
      run: () => goto('/')
    },
    {
      id: 'nav-overview',
      group: 'Navigate',
      title: i18n.t('nav.overview'),
      subtitle: '/dashboard — Gateway KPIs & recent traffic',
      icon: 'overview',
      run: () => goto('/dashboard')
    },
    {
      id: 'nav-providers',
      group: 'Navigate',
      title: i18n.t('nav.providers'),
      subtitle: '/dashboard/providers — Connections, nodes & proxy pools',
      icon: 'server',
      run: () => goto('/dashboard/providers')
    },
    {
      id: 'nav-combos',
      group: 'Navigate',
      title: i18n.t('nav.combos'),
      subtitle: '/dashboard/combos — Multi-model fallback & fusion pipelines',
      icon: 'layers',
      run: () => goto('/dashboard/combos')
    },
    {
      id: 'nav-models',
      group: 'Navigate',
      title: i18n.t('nav.models'),
      subtitle: '/dashboard/models — Cooldowns, aliases, custom & disabled',
      icon: 'cpu',
      run: () => goto('/dashboard/models')
    },
    {
      id: 'nav-translator',
      group: 'Navigate',
      title: i18n.t('nav.translator'),
      subtitle: '/dashboard/translator — Live 3-step protocol debugger',
      icon: 'code',
      run: () => goto('/dashboard/translator')
    },
    {
      id: 'nav-usage',
      group: 'Navigate',
      title: i18n.t('nav.usage'),
      subtitle: '/dashboard/usage — Daily charts, spend & request details',
      icon: 'bar-chart',
      run: () => goto('/dashboard/usage')
    },
    {
      id: 'nav-keys',
      group: 'Navigate',
      title: i18n.t('nav.keys'),
      subtitle: '/dashboard/keys — Client API keys, quotas & model scopes',
      icon: 'key',
      run: () => goto('/dashboard/keys')
    },
    {
      id: 'nav-settings',
      group: 'Navigate',
      title: i18n.t('nav.settings'),
      subtitle: '/dashboard/settings — Routing, proxy, security & backup',
      icon: 'settings',
      run: () => goto('/dashboard/settings')
    },
    {
      id: 'act-theme',
      group: 'Actions',
      title: theme.mode === 'dark' ? 'Switch to Light Theme' : 'Switch to Dark Theme',
      subtitle: 'Toggle surface appearance immediately',
      icon: theme.mode === 'dark' ? 'sun' : 'moon',
      run: () => {
        theme.toggle();
        toasts.info(`Switched to ${theme.mode} theme`);
      }
    },
    {
      id: 'act-clear-cooldowns',
      group: 'Actions',
      title: 'Clear All Active Cooldowns',
      subtitle: 'Reset rate-limit locks across all provider connections',
      icon: 'zap',
      run: async () => {
        try {
          const res = await api.clearCooldown({});
          toasts.success(
            res.cleared > 0
              ? `Cleared cooldowns on ${res.cleared} connection(s)`
              : 'No active cooldowns to clear'
          );
          modelsLoaded = false;
        } catch (err) {
          toasts.error(err instanceof Error ? err.message : 'Sign in required to clear cooldowns');
        }
      }
    },
    {
      id: 'act-copy-endpoint',
      group: 'Actions',
      title: 'Copy OpenAI Base URL',
      subtitle: typeof window !== 'undefined' ? `${window.location.origin}/v1` : '/v1',
      icon: 'copy',
      run: async () => {
        if (typeof window === 'undefined') return;
        await navigator.clipboard.writeText(`${window.location.origin}/v1`);
        toasts.success('Copied OpenAI base URL');
      }
    }
  ]);

  let filteredActions = $derived.by<CommandAction[]>(() => {
    const q = query.trim().toLowerCase();
    const matchedNav = q
      ? baseActions.filter(
          (a) =>
            a.title.toLowerCase().includes(q) ||
            (a.subtitle?.toLowerCase().includes(q) ?? false) ||
            a.group.toLowerCase().includes(q)
        )
      : baseActions;

    const modelMatches: CommandAction[] = (
      q
        ? cachedModels.filter(
            (m) =>
              m.id.toLowerCase().includes(q) ||
              m.providerName.toLowerCase().includes(q) ||
              m.status.toLowerCase().includes(q)
          )
        : cachedModels.slice(0, 6)
    )
      .slice(0, 8)
      .map((m) => ({
        id: `model-${m.id}`,
        group: 'Models — Click to Copy ID',
        title: m.id,
        subtitle: `${m.providerName} · ${m.status}${m.isCombo ? ' · combo' : ''}`,
        icon: m.isCombo ? 'layers' : 'cpu',
        run: async () => {
          await navigator.clipboard.writeText(m.id);
          toasts.success(`Copied ${m.id}`);
          if (!isDashboard()) {
            // Stay on current page after copy
          }
        }
      }));

    return [...matchedNav, ...modelMatches];
  });

  $effect(() => {
    if (activeIndex >= filteredActions.length) {
      activeIndex = Math.max(0, filteredActions.length - 1);
    }
  });

  async function execute(action: CommandAction) {
    commandPalette.close();
    await action.run();
  }

  function handleGlobalKeydown(e: KeyboardEvent) {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      commandPalette.toggle();
      return;
    }
    if (!commandPalette.isOpen) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      commandPalette.close();
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (filteredActions.length > 0) {
        activeIndex = (activeIndex + 1) % filteredActions.length;
      }
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (filteredActions.length > 0) {
        activeIndex = (activeIndex - 1 + filteredActions.length) % filteredActions.length;
      }
    } else if (e.key === 'Enter') {
      const target = filteredActions[activeIndex];
      if (target) {
        e.preventDefault();
        void execute(target);
      }
    }
  }
</script>

<svelte:window onkeydown={handleGlobalKeydown} />

{#if commandPalette.isOpen}
  <div
    class="fixed inset-0 z-50 flex items-start justify-center bg-black/50 px-4 pt-[12vh]"
    role="dialog"
    aria-modal="true"
    aria-label="Command palette"
  >
    <button
      type="button"
      class="fixed inset-0 cursor-default"
      aria-label="Close command palette"
      onclick={() => commandPalette.close()}
    ></button>

    <div
      class="relative z-10 w-full max-w-xl overflow-hidden rounded-xl border border-border-strong bg-panel shadow-xl"
    >
      <div class="flex items-center gap-2.5 border-b border-border px-3.5 py-2.5">
        <Icon name="search" size={16} class="shrink-0 text-subtle" />
        <input
          bind:this={inputEl}
          bind:value={query}
          type="text"
          class="w-full bg-transparent text-sm text-ink placeholder:text-subtle focus:outline-none"
          placeholder={i18n.t('common.commandHint')}
        />
        <span class="kbd">ESC</span>
      </div>

      <div class="max-h-[56vh] overflow-y-auto p-1.5">
        {#if filteredActions.length === 0}
          <div class="px-4 py-8 text-center text-sm text-subtle">
            No matching pages, actions, or models.
          </div>
        {:else}
          {#each filteredActions as item, idx (item.id)}
            {#if idx === 0 || filteredActions[idx - 1].group !== item.group}
              <div
                class="px-2.5 pt-2.5 pb-1 text-[11px] font-semibold tracking-wide text-subtle uppercase"
              >
                {item.group}
              </div>
            {/if}
            <button
              type="button"
              class="flex w-full items-center gap-3 rounded-lg px-2.5 py-2 text-left transition-colors"
              class:bg-accent-soft={idx === activeIndex}
              class:text-accent={idx === activeIndex}
              class:text-ink={idx !== activeIndex}
              onmouseenter={() => (activeIndex = idx)}
              onclick={() => execute(item)}
            >
              <span
                class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md border border-border bg-panel-subtle"
              >
                <Icon name={item.icon} size={14} />
              </span>
              <span class="min-w-0 flex-1">
                <span class="block truncate text-sm font-medium">{item.title}</span>
                {#if item.subtitle}
                  <span class="block truncate text-xs text-subtle">{item.subtitle}</span>
                {/if}
              </span>
              {#if idx === activeIndex}
                <span class="kbd">↵</span>
              {/if}
            </button>
          {/each}
        {/if}
      </div>

      <div
        class="flex items-center justify-between border-t border-border bg-rail px-3.5 py-2 text-[11px] text-subtle"
      >
        <div class="flex items-center gap-3">
          <span><span class="kbd">↑↓</span> navigate</span>
          <span><span class="kbd">↵</span> run</span>
        </div>
        <span class="font-mono">Ctrl+K</span>
      </div>
    </div>
  </div>
{/if}
