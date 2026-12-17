<script lang="ts">
  import { i18n, LOCALES } from '$lib/stores/i18n.svelte';
  import Icon from './Icon.svelte';

  let open = $state(false);

  let current = $derived(LOCALES.find((l) => l.code === i18n.locale) ?? LOCALES[0]);

  async function select(code: string) {
    open = false;
    await i18n.setLocale(code);
  }

  function handleWindowClick(e: MouseEvent) {
    if (!open) return;
    const target = e.target as HTMLElement | null;
    if (!target?.closest('[data-locale-menu]')) {
      open = false;
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && open) open = false;
  }
</script>

<svelte:window onclick={handleWindowClick} onkeydown={handleKeydown} />

<div class="relative" data-locale-menu>
  <button
    type="button"
    class="btn btn-secondary btn-sm h-8 gap-1.5 px-2.5"
    aria-haspopup="menu"
    aria-expanded={open}
    aria-label="Change language"
    onclick={() => (open = !open)}
  >
    <Icon name="globe" size={14} class="text-subtle" />
    <span class="font-mono text-[11px] font-semibold">{current.short}</span>
  </button>

  {#if open}
    <div
      role="menu"
      class="absolute right-0 z-40 mt-1.5 w-44 rounded-lg border border-border bg-panel p-1 shadow-md"
    >
      {#each LOCALES as opt}
        <button
          type="button"
          role="menuitemradio"
          aria-checked={opt.code === i18n.locale}
          class="flex w-full items-center justify-between rounded-md px-2.5 py-1.5 text-left text-xs transition-colors"
          class:bg-accent-soft={opt.code === i18n.locale}
          class:text-accent={opt.code === i18n.locale}
          class:font-semibold={opt.code === i18n.locale}
          class:text-ink={opt.code !== i18n.locale}
          class:hover:bg-panel-subtle={opt.code !== i18n.locale}
          onclick={() => select(opt.code)}
        >
          <span>{opt.label}</span>
          <span class="font-mono text-[10px] opacity-75">{opt.short}</span>
        </button>
      {/each}
    </div>
  {/if}
</div>
