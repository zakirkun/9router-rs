<script lang="ts">
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from './Icon.svelte';
</script>

{#if toasts.items.length > 0}
  <div
    class="fixed right-4 bottom-4 z-50 flex max-w-sm flex-col gap-2"
    role="status"
    aria-live="polite"
  >
    {#each toasts.items as item (item.id)}
      <div
        class="flex items-start gap-2.5 rounded-lg border bg-panel px-3.5 py-2.5 text-sm text-ink shadow-md"
        class:border-danger={item.kind === 'error'}
        class:border-success={item.kind === 'success'}
        class:border-border-strong={item.kind === 'info'}
      >
        <span
          class="mt-0.5 shrink-0"
          class:text-danger={item.kind === 'error'}
          class:text-success={item.kind === 'success'}
          class:text-accent={item.kind === 'info'}
        >
          <Icon
            name={item.kind === 'error' ? 'alert' : item.kind === 'success' ? 'check' : 'activity'}
            size={15}
          />
        </span>
        <span class="flex-1 leading-snug">{item.message}</span>
        <button
          type="button"
          class="shrink-0 text-subtle transition-colors hover:text-ink"
          onclick={() => toasts.dismiss(item.id)}
          aria-label="Dismiss notification"
        >
          <Icon name="x" size={14} />
        </button>
      </div>
    {/each}
  </div>
{/if}
