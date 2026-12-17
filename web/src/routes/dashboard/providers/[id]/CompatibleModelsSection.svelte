<script>
  import { Button } from "$lib/shared/components";
  import { getProviderCustomModelRows } from "$lib/shared/utils/providerCustomModels";

  let {
    providerStorageAlias,
    providerDisplayAlias,
    modelAliases,
    customModels = undefined,
    copied = undefined,
    onCopy,
    onSetAlias = undefined,
    onDeleteAlias,
    onAddCustomModel,
    onDeleteCustomModel,
    connections,
    isAnthropic = false,
  } = $props();

  let newModel = $state("");
  let adding = $state(false);
  let importing = $state(false);
  let testingModelId = $state(null);
  let modelTestResults = $state({});

  const handleTestModel = async (modelId) => {
    if (testingModelId) return;
    testingModelId = modelId;
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerStorageAlias}/${modelId}` }),
      });
      const data = await res.json();
      const ok = res.ok && data.ok === true;
      const error = ok ? null : data.error || `Model test failed (HTTP ${res.status})`;
      modelTestResults = { ...modelTestResults, [modelId]: { ok, error } };
    } catch {
      modelTestResults = { ...modelTestResults, [modelId]: { ok: false, error: "Model test failed" } };
    } finally {
      testingModelId = null;
    }
  };

  const allModels = $derived(
    getProviderCustomModelRows({
      customModels,
      modelAliases,
      providerAlias: providerStorageAlias,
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

  const handleImport = async () => {
    if (importing) return;
    const activeConnection = connections.find((conn) => conn.isActive !== false);
    if (!activeConnection) return;

    importing = true;
    try {
      const res = await fetch(`/api/providers/${activeConnection.id}/models`);
      const data = await res.json();
      if (!res.ok) {
        alert(data.error || "Failed to import models");
        return;
      }
      const models = data.models || [];
      if (models.length === 0) {
        alert("No models returned from /models.");
        return;
      }
      let importedCount = 0;
      for (const model of models) {
        const modelId = model.id || model.name || model.model;
        if (!modelId) continue;
        if (allModels.some((entry) => entry.id === modelId)) continue;
        await onAddCustomModel(modelId);
        importedCount += 1;
      }
      if (importedCount === 0) {
        alert("No new models were added.");
      }
    } catch (error) {
      console.log("Error importing models:", error);
    } finally {
      importing = false;
    }
  };

  const canImport = $derived(connections.some((conn) => conn.isActive !== false));
</script>

{#snippet CompatibleModelRow({ modelId, fullModel, copied: copiedVal, onCopy: copyFn, onDeleteAlias: deleteFn, onTest, testResult, isTesting })}
  {@const testStatus = testResult ? (testResult.ok ? "ok" : "error") : null}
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
      {#if testStatus === "error" && !isTesting}
        <p role="status" class="mt-1 break-words text-xs text-red-500">{testResult.error}</p>
      {/if}
    </div>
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
    Add {isAnthropic ? "Anthropic" : "OpenAI"}-compatible models manually or import them from the /models endpoint.
  </p>

  <div class="flex items-end gap-2 flex-wrap">
    <div class="flex-1 min-w-[240px]">
      <label for="new-compatible-model-input" class="text-xs text-text-muted mb-1 block">Model ID</label>
      <input
        id="new-compatible-model-input"
        type="text"
        value={newModel}
        oninput={(e) => (newModel = e.currentTarget.value)}
        onkeydown={(e) => e.key === "Enter" && handleAdd()}
        placeholder={isAnthropic ? "claude-3-opus-20240229" : "gpt-4o"}
        class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
      />
    </div>
    <Button size="sm" icon="add" onclick={handleAdd} disabled={!newModel.trim() || adding}>
      {adding ? "Adding..." : "Add"}
    </Button>
    <Button size="sm" variant="secondary" icon="download" onclick={handleImport} disabled={!canImport || importing}>
      {importing ? "Importing..." : "Import from /models"}
    </Button>
  </div>

  {#if !canImport}
    <p class="text-xs text-text-muted">
      Add a connection to enable importing models.
    </p>
  {/if}

  {#if allModels.length > 0}
    <div class="flex flex-col gap-3">
      {#each allModels as { id, alias, source } (`${source}-${providerStorageAlias}/${id}`)}
        {@render CompatibleModelRow({
          modelId: id,
          fullModel: `${providerDisplayAlias}/${id}`,
          copied,
          onCopy,
          onDeleteAlias: () => (source === "custom" ? onDeleteCustomModel(id) : onDeleteAlias(alias)),
          onTest: connections.length > 0 ? () => handleTestModel(id) : undefined,
          testResult: modelTestResults[id],
          isTesting: testingModelId === id,
        })}
      {/each}
    </div>
  {/if}
</div>
