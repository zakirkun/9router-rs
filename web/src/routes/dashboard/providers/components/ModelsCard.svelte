<script>
  import { onMount } from "svelte";
  import { applyQoderModelNames } from "$lib/shared/utils/providerCustomModels";
  import { Card, Button, Modal } from "$lib/shared/components";
  import { getModelsByProviderId, getModelKind } from "$lib/shared/constants/models";
  import { getProviderAlias } from "$lib/shared/constants/providers";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import ModelRow from "./ModelRow.svelte";

  // Self-contained card: shows models for a provider, filtered by optional `kindFilter`.
  // kindFilter: if provided, only shows models with matching type/kinds field.
  let { providerId, kindFilter = undefined, providerAliasOverride = undefined } = $props();

  const clipboard = useCopyToClipboard();
  let modelAliases = $state({});
  let customModels = $state([]);
  let modelTestResults = $state({});
  let testingModelId = $state(null);
  let testError = $state("");
  let showAddCustomModel = $state(false);
  let customModelId = $state("");

  const providerAlias = $derived(providerAliasOverride || getProviderAlias(providerId));
  const effectiveType = $derived(kindFilter || "llm");

  const fetchData = async () => {
    try {
      const [aliasRes, customRes] = await Promise.all([
        fetch("/api/models/alias"),
        fetch("/api/models/custom", { cache: "no-store" }),
      ]);
      const aliasData = await aliasRes.json();
      const customData = await customRes.json();
      if (aliasRes.ok) modelAliases = aliasData.aliases || {};
      if (customRes.ok) customModels = customData.models || [];
    } catch (e) { console.log("ModelsCard fetch error:", e); }
  };

  onMount(() => {
    fetchData();
  });

  const handleSetAlias = async (modelId, alias) => {
    const fullModel = `${providerAlias}/${modelId}`;
    try {
      const res = await fetch("/api/models/alias", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: fullModel, alias }),
      });
      if (res.ok) await fetchData();
    } catch (e) { console.log("set alias error:", e); }
  };

  const handleDeleteAlias = async (alias) => {
    try {
      const res = await fetch(`/api/models/alias?alias=${encodeURIComponent(alias)}`, { method: "DELETE" });
      if (res.ok) await fetchData();
    } catch (e) { console.log("delete alias error:", e); }
  };

  const handleAddCustomModel = async (modelId) => {
    try {
      const res = await fetch("/api/models/custom", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerAlias, id: modelId, type: effectiveType }),
      });
      if (res.ok) {
        await fetchData();
        window.dispatchEvent(new CustomEvent("customModelChanged"));
      }
    } catch (e) { console.log("add custom model error:", e); }
  };

  const handleDeleteCustomModel = async (modelId) => {
    try {
      const params = new URLSearchParams({ providerAlias, id: modelId, type: effectiveType });
      const res = await fetch(`/api/models/custom?${params}`, { method: "DELETE" });
      if (res.ok) {
        await fetchData();
        window.dispatchEvent(new CustomEvent("customModelChanged"));
      }
    } catch (e) { console.log("delete custom model error:", e); }
  };

  const handleTestModel = async (modelId) => {
    if (testingModelId) return;
    testingModelId = modelId;
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerAlias}/${modelId}`, kind: kindFilter }),
      });
      const data = await res.json();
      modelTestResults = { ...modelTestResults, [modelId]: data.ok ? "ok" : "error" };
      testError = data.ok ? "" : (data.error || "Model not reachable");
    } catch {
      modelTestResults = { ...modelTestResults, [modelId]: "error" };
      testError = "Network error";
    } finally { testingModelId = null; }
  };

  const handleSaveCustomModel = () => {
    if (!customModelId.trim()) return;
    const trimmed = customModelId.trim();
    customModelId = "";
    (async () => {
      await handleAddCustomModel(trimmed);
      showAddCustomModel = false;
    })();
  };

  // Built-in models — filter by kindFilter if provided
  const allBuiltIn = $derived(getModelsByProviderId(providerId));
  const builtInModels = $derived(
    kindFilter
      ? allBuiltIn.filter((m) => {
          if (m.kinds) return m.kinds.includes(kindFilter);
          return getModelKind(m, "llm") === kindFilter;
        })
      : allBuiltIn
  );

  // Custom models for this provider + kind, dedupe vs built-in
  const myCustomModels = $derived(
    customModels.filter(
      (m) => m.providerAlias === providerAlias
        && getModelKind(m, "llm") === effectiveType
        && !builtInModels.some((b) => b.id === m.id)
    )
  );

  const displayModels = $derived(applyQoderModelNames(builtInModels, customModels, providerAlias));
</script>

<Card>
  <div class="flex items-center justify-between mb-4">
    <h2 class="text-lg font-semibold">Models{kindFilter ? ` — ${kindFilter.toUpperCase()}` : ""}</h2>
  </div>
  {#if testError}
    <p class="text-xs text-red-500 mb-3 break-words">{testError}</p>
  {/if}

  <div class="flex flex-wrap gap-3">
    {#each displayModels as model (model.id)}
      {@const fullModel = `${providerAlias}/${model.id}`}
      {@const existingAlias = Object.entries(modelAliases).find(([, m]) => m === fullModel)?.[0]}
      <ModelRow
        {model}
        fullModel={`${providerAlias}/${model.id}`}
        alias={existingAlias}
        copied={clipboard.copied}
        onCopy={clipboard.copy}
        onSetAlias={(alias) => handleSetAlias(model.id, alias)}
        onDeleteAlias={() => handleDeleteAlias(existingAlias)}
        testStatus={modelTestResults[model.id]}
        onTest={() => handleTestModel(model.id)}
        isTesting={testingModelId === model.id}
        isFree={model.isFree}
      />
    {/each}

    {#each myCustomModels as model (`${model.id}-${model.type}`)}
      <ModelRow
        model={{ id: model.id, name: model.name }}
        fullModel={`${providerAlias}/${model.id}`}
        copied={clipboard.copied}
        onCopy={clipboard.copy}
        onSetAlias={() => {}}
        onDeleteAlias={() => handleDeleteCustomModel(model.id)}
        testStatus={modelTestResults[model.id]}
        onTest={() => handleTestModel(model.id)}
        isTesting={testingModelId === model.id}
        isCustom
      />
    {/each}

    <button
      onclick={() => (showAddCustomModel = true)}
      class="flex items-center gap-1.5 px-3 py-2 rounded-lg border border-dashed border-black/15 dark:border-white/15 text-xs text-text-muted hover:text-primary hover:border-primary/40 transition-colors"
    >
      <span class="material-symbols-outlined text-sm">add</span>
      Add Model
    </button>
  </div>
</Card>

<Modal isOpen={showAddCustomModel} title="Add Custom Model" onClose={() => (showAddCustomModel = false)}>
  <div class="flex flex-col gap-4">
    <div>
      <label class="text-xs text-text-muted mb-1 block">Model ID</label>
      <!-- svelte-ignore a11y_autofocus -->
      <input
        class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        value={customModelId}
        oninput={(e) => (customModelId = e.target.value)}
        onkeydown={(e) => e.key === "Enter" && handleSaveCustomModel()}
        placeholder="e.g. tts-1-hd"
        autofocus
      />
    </div>
    <div class="flex gap-2">
      <Button onClick={handleSaveCustomModel} fullWidth disabled={!customModelId.trim()}>Add</Button>
      <Button onClick={() => (showAddCustomModel = false)} variant="ghost" fullWidth>Cancel</Button>
    </div>
  </div>
</Modal>
