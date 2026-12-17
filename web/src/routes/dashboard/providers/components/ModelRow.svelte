<script>
  let {
    model,
    fullModel,
    alias = undefined,
    copied = undefined,
    onCopy,
    onSetAlias = undefined,
    testStatus = undefined,
    isCustom = false,
    isFree = false,
    onDeleteAlias = undefined,
    onTest = undefined,
    isTesting = false,
  } = $props();

  const borderColor = $derived(
    testStatus === "ok"
      ? "border-green-500/40"
      : testStatus === "error"
        ? "border-red-500/40"
        : "border-border"
  );
  const iconColor = $derived(
    testStatus === "ok" ? "#22c55e" : testStatus === "error" ? "#ef4444" : undefined
  );
</script>

<div class={`group px-3 py-2 rounded-lg border ${borderColor} hover:bg-sidebar/50`}>
  <div class="flex items-center gap-2">
    <span class="material-symbols-outlined text-base" style:color={iconColor}>
      {testStatus === "ok" ? "check_circle" : testStatus === "error" ? "cancel" : "smart_toy"}
    </span>
    <div class="flex flex-col gap-1">
      <code class="text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded">{fullModel}</code>
      {#if model.name}
        <span class="text-[9px] text-text-muted/70 italic pl-1">{model.name}</span>
      {/if}
    </div>
    {#if onTest}
      <div class="relative group/btn">
        <button
          type="button"
          aria-label={`Test ${fullModel}`}
          onclick={onTest}
          disabled={isTesting}
          class={`p-0.5 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-opacity ${isTesting ? "opacity-100" : "opacity-100 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100"}`}
        >
          <span
            class="material-symbols-outlined text-sm"
            style:animation={isTesting ? "spin 1s linear infinite" : undefined}
          >
            {isTesting ? "progress_activity" : "science"}
          </span>
        </button>
        <span class="pointer-events-none absolute mt-1 top-5 left-1/2 -translate-x-1/2 text-[10px] text-text-muted whitespace-nowrap opacity-0 group-hover/btn:opacity-100 transition-opacity">
          {isTesting ? "Testing..." : "Test"}
        </span>
      </div>
    {/if}
    <div class="relative group/btn">
      <button
        type="button"
        aria-label={`Copy ${fullModel}`}
        onclick={() => onCopy(fullModel, `model-${model.id}`)}
        class="p-0.5 hover:bg-sidebar rounded text-text-muted hover:text-primary"
      >
        <span class="material-symbols-outlined text-sm">{copied === `model-${model.id}` ? "check" : "content_copy"}</span>
      </button>
      <span class="pointer-events-none absolute mt-1 top-5 left-1/2 -translate-x-1/2 text-[10px] text-text-muted whitespace-nowrap opacity-0 group-hover/btn:opacity-100 transition-opacity">
        {copied === `model-${model.id}` ? "Copied!" : "Copy"}
      </span>
    </div>
    {#if isFree}
      <span class="text-[10px] font-bold text-green-700 dark:text-green-400 bg-green-500/10 px-1.5 py-0.5 rounded">FREE</span>
    {/if}
    {#if isCustom}
      <button
        type="button"
        aria-label={`Remove ${fullModel}`}
        onclick={onDeleteAlias}
        class="p-0.5 hover:bg-red-500/10 rounded text-text-muted hover:text-red-500 opacity-100 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 transition-opacity ml-auto"
        title="Remove custom model"
      >
        <span class="material-symbols-outlined text-sm">close</span>
      </button>
    {/if}
  </div>
</div>
