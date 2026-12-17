<script>
  import { Button } from "$lib/shared/components";
  import { getProviderCustomModelRows } from "$lib/shared/utils/providerCustomModels";

  let {
    providerAlias,
    modelAliases,
    customModels = undefined,
    copied = undefined,
    onCopy,
    onDeleteAlias,
    onAddCustomModel,
    onDeleteCustomModel,
  } = $props();

  let newModel = $state("");
  let adding = $state(false);

  const allModels = $derived(
    getProviderCustomModelRows({
      customModels,
      modelAliases,
      providerAlias,
      type: "llm",
    })
  );

  const handleAdd = async () => {
    if (!newModel.trim() || adding) return;
    const modelId = newModel.trim();

    if (allModels.some((model) => model.id === modelId)) {
      alert("Model already exists for this provider.");
      return;
    }

    adding = true;
    try {
      await onAddCustomModel(modelId);
      newModel = "";
    } catch (error) {
      console.log("Error adding model:", error);
    } finally {
      adding = false;
    }
  };
</script>

{#snippet PassthroughModelRow({ modelId, fullModel, copied: copiedVal, onCopy: copyFn, onDeleteAlias: deleteFn, onTest = undefined, testStatus = undefined, isTesting = false })}
  {@const borderColor = testStatus === "ok"
    ? "border-green-500/40"
    : testStatus === "error"
    ? "border-red-500/40"
    : "border-border"}
  {@const iconColor = testStatus === "ok"
    ? "#22c55e"
    : testStatus === "error"
    ? "#ef4444"
    : undefined}
  <div class={`flex items-center gap-3 p-3 rounded-lg border ${borderColor} hover:bg-sidebar/50`}>
    <span
      class="material-symbols-outlined text-base text-text-muted"
      style={iconColor ? `color: ${iconColor}` : undefined}
    >
      {testStatus === "ok" ? "check_circle" : testStatus === "error" ? "cancel" : "smart_toy"}
    </span>

    <div class="flex-1 min-w-0">
      <p class="text-sm font-medium truncate">{modelId}</p>

      <div class="flex items-center gap-1 mt-1">
        <code class="text-xs text-text-muted font-mono bg-sidebar px-1.5 py-0.5 rounded">{fullModel}</code>
        <div class="relative group/btn">
          <button
            onclick={() => copyFn(fullModel, `model-${modelId}`)}
            class="p-0.5 hover:bg-sidebar rounded text-text-muted hover:text-primary"
          >
            <span class="material-symbols-outlined text-sm">
              {copiedVal === `model-${modelId}` ? "check" : "content_copy"}
            </span>
          </button>
          <span class="pointer-events-none absolute top-5 left-1/2 -translate-x-1/2 text-[10px] text-text-muted whitespace-nowrap opacity-0 group-hover/btn:opacity-100 transition-opacity">
            {copiedVal === `model-${modelId}` ? "Copied!" : "Copy"}
          </span>
        </div>
        {#if onTest}
          <div class="relative group/btn">
            <button
              onclick={onTest}
              disabled={isTesting}
              class="p-0.5 hover:bg-sidebar rounded text-text-muted hover:text-primary transition-colors"
            >
              <span class="material-symbols-outlined text-sm" style={isTesting ? "animation: spin 1s linear infinite" : undefined}>
                {isTesting ? "progress_activity" : "science"}
              </span>
            </button>
            <span class="pointer-events-none absolute top-5 left-1/2 -translate-x-1/2 text-[10px] text-text-muted whitespace-nowrap opacity-0 group-hover/btn:opacity-100 transition-opacity">
              {isTesting ? "Testing..." : "Test"}
            </span>
          </div>
        {/if}
      </div>
    </div>

    <!-- Delete button -->
    <button
      onclick={deleteFn}
      class="p-1 hover:bg-red-50 rounded text-red-500"
      title="Remove model"
    >
      <span class="material-symbols-outlined text-sm">delete</span>
    </button>
  </div>
{/snippet}

<div class="flex flex-col gap-4">
  <p class="text-sm text-text-muted">
    OpenRouter supports any model. Add models and create aliases for quick access.
  </p>

  <!-- Add new model -->
  <div class="flex items-end gap-2">
    <div class="flex-1">
      <label for="new-model-input" class="text-xs text-text-muted mb-1 block">Model ID (from OpenRouter)</label>
      <input
        id="new-model-input"
        type="text"
        value={newModel}
        oninput={(e) => (newModel = e.currentTarget.value)}
        onkeydown={(e) => e.key === "Enter" && handleAdd()}
        placeholder="anthropic/claude-3-opus"
        class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
      />
    </div>
    <Button size="sm" icon="add" onclick={handleAdd} disabled={!newModel.trim() || adding}>
      {adding ? "Adding..." : "Add"}
    </Button>
  </div>

  <!-- Models list -->
  {#if allModels.length > 0}
    <div class="flex flex-col gap-3">
      {#each allModels as { id, fullModel, alias, source } (`${source}-${fullModel}`)}
        {@render PassthroughModelRow({
          modelId: id,
          fullModel,
          copied,
          onCopy,
          onDeleteAlias: () => (source === "custom" ? onDeleteCustomModel(id) : onDeleteAlias(alias)),
        })}
      {/each}
    </div>
  {/if}
</div>
