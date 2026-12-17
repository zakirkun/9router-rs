<script>
  import { Input } from "$lib/shared/components";

  let { label, url, copyId, copied, onCopy, badge = undefined, actions = undefined } = $props();
</script>

<div class="flex items-center gap-2">
  <span
    class={`flex h-9 shrink-0 items-center text-xs font-mono min-w-[88px] ${
      badge === "CF" || badge === "TS" ? "text-primary" : "text-text-muted"
    }`}
  >{label}</span>
  <Input value={url} readonly aria-label={`${label} endpoint URL`} class="flex-1 font-mono text-sm" inputClassName="h-9 py-0" />
  <button
    type="button"
    onclick={() => onCopy?.(url, copyId)}
    aria-label={`Copy ${label} endpoint URL`}
    class="flex size-9 shrink-0 items-center justify-center rounded-lg text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
  >
    <span aria-hidden="true" class="material-symbols-outlined text-[18px]">{copied === copyId ? "check" : "content_copy"}</span>
  </button>
  {#if typeof actions === "function"}
    {@render actions()}
  {:else if actions}
    {actions}
  {/if}
</div>
