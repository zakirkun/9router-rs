<script>
  let { index, model, isFirst, isLast, onEdit, onMoveUp, onMoveDown, onRemove } = $props();

  let editing = $state(false);
  let draft = $state("");

  $effect(() => {
    draft = model;
  });

  function autofocus(node) {
    node.focus();
  }

  function commit() {
    const trimmed = draft.trim();
    if (trimmed && trimmed !== model) onEdit?.(trimmed);
    else draft = model;
    editing = false;
  }

  function handleKeyDown(e) {
    if (e.key === "Enter") commit();
    if (e.key === "Escape") {
      draft = model;
      editing = false;
    }
  }
</script>

<div class="group flex min-w-0 items-center gap-1.5 rounded-md bg-black/[0.02] px-2 py-1 transition-colors hover:bg-black/[0.04] dark:bg-white/[0.02] dark:hover:bg-white/[0.04]">
  <span class="text-[10px] font-medium text-text-muted w-3 text-center shrink-0">{index + 1}</span>
  {#if editing}
    <input
      use:autofocus
      value={draft}
      oninput={(e) => (draft = e.currentTarget.value)}
      onblur={commit}
      onkeydown={handleKeyDown}
      class="min-w-0 flex-1 rounded border border-brand-500/40 bg-white px-1.5 py-0.5 font-mono text-xs text-text-main outline-none dark:bg-black/20"
    />
  {:else}
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="min-w-0 flex-1 cursor-text truncate rounded px-1.5 py-0.5 font-mono text-xs text-text-main hover:bg-black/5 dark:hover:bg-white/5"
      onclick={() => (editing = true)}
      title="Click to edit"
    >
      {model}
    </div>
  {/if}
  <div class="flex shrink-0 items-center gap-0.5">
    <button
      type="button"
      onclick={onMoveUp}
      disabled={isFirst}
      class={`p-0.5 rounded ${isFirst ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
      title="Move up"
    >
      <span class="material-symbols-outlined text-[12px]">arrow_upward</span>
    </button>
    <button
      type="button"
      onclick={onMoveDown}
      disabled={isLast}
      class={`p-0.5 rounded ${isLast ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
      title="Move down"
    >
      <span class="material-symbols-outlined text-[12px]">arrow_downward</span>
    </button>
  </div>
  <button
    type="button"
    onclick={onRemove}
    class="p-0.5 hover:bg-red-500/10 rounded text-text-muted hover:text-red-500 transition-all"
    title="Remove"
  >
    <span class="material-symbols-outlined text-[12px]">close</span>
  </button>
</div>
