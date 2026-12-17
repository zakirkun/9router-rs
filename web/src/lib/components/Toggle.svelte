<script lang="ts">
  let {
    checked = $bindable(false),
    label = '',
    description = '',
    disabled = false,
    onchange
  }: {
    checked?: boolean;
    label?: string;
    description?: string;
    disabled?: boolean;
    onchange?: (next: boolean) => void;
  } = $props();

  function toggle() {
    if (disabled) return;
    checked = !checked;
    onchange?.(checked);
  }
</script>

<button
  type="button"
  role="switch"
  aria-checked={checked}
  {disabled}
  onclick={toggle}
  class="group flex w-full items-start justify-between gap-4 rounded-lg border border-border bg-panel px-3.5 py-2.5 text-left transition-colors hover:border-border-strong disabled:cursor-not-allowed disabled:opacity-50"
>
  <span class="min-w-0">
    {#if label}
      <span class="block text-sm font-medium text-ink">{label}</span>
    {/if}
    {#if description}
      <span class="mt-0.5 block text-xs leading-relaxed text-subtle">{description}</span>
    {/if}
  </span>
  <span
    class="relative mt-0.5 inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors"
    class:border-accent={checked}
    class:bg-accent={checked}
    class:border-border-strong={!checked}
    class:bg-panel-subtle={!checked}
  >
    <span
      class="inline-block h-3.5 w-3.5 rounded-full transition-transform"
      class:translate-x-4={checked}
      class:translate-x-0.5={!checked}
      class:bg-accent-ink={checked}
      class:bg-subtle={!checked}
    ></span>
  </span>
</button>
