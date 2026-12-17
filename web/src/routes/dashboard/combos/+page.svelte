<script>
  import { untrack } from "svelte";
  import { Card, Button, CardSkeleton, ConfirmModal, Select } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { useModelCaps } from "$lib/shared/hooks/useModelCaps.svelte.js";
  import { translate } from "$lib/i18n/runtime";
  import ComboCard from "./ComboCard.svelte";
  import CapacityAdapterCap from "./CapacityAdapterCap.svelte";
  import ComboEditModal from "./ComboEditModal.svelte";

  const CAPACITY_ADAPTER_CAPS = [
    { key: "vision", label: "Vision", icon: "visibility", desc: "images (png, jpg, webp, …)" },
    { key: "audioInput", label: "Audio", icon: "graphic_eq", desc: "audio input" },
  ];
  const DEFAULT_FALLBACK_MODEL = "oc/mimo-v2.6-flash-free";
  const EMPTY_CAP_ENTRY = { enabled: true, roundRobin: false, models: [] };
  const EMPTY_CAPACITY_ADAPTER = {
    vision: { ...EMPTY_CAP_ENTRY },
    pdf: { ...EMPTY_CAP_ENTRY },
    audioInput: { ...EMPTY_CAP_ENTRY },
    videoInput: { ...EMPTY_CAP_ENTRY },
  };
  const upgradeLegacyModel = (m) => (m === "oc/mimo-v2.5-free" ? DEFAULT_FALLBACK_MODEL : m);

  function normalizeCapEntry(entry) {
    if (Array.isArray(entry)) {
      return {
        enabled: true,
        roundRobin: false,
        models: entry.map((e) => upgradeLegacyModel(e?.model || e)).filter(Boolean),
      };
    }
    if (entry && typeof entry === "object") {
      return {
        enabled: entry.enabled !== false,
        roundRobin: !!entry.roundRobin,
        models: Array.isArray(entry.models) ? entry.models.map(upgradeLegacyModel).filter(Boolean) : [],
      };
    }
    return { ...EMPTY_CAP_ENTRY };
  }

  const STRATEGY_OPTIONS = [
    { value: "fallback", label: "Fallback — try in order" },
    { value: "round-robin", label: "Round Robin — rotate" },
    { value: "smart", label: "Smart Router — System One" },
    { value: "fusion", label: "Fusion — panel + judge" },
  ];

  let combos = $state([]);
  let loading = $state(true);
  let showCreateModal = $state(false);
  let editingCombo = $state(null);
  let activeProviders = $state([]);
  let comboStrategies = $state({});
  let capacityAdapter = $state(EMPTY_CAPACITY_ADAPTER);
  let confirmState = $state(null);
  let presetLoading = $state(null);
  let selectedIds = $state([]);
  let bulkBusy = $state(false);
  let searchQuery = $state("");
  let selectAllEl = $state(null);

  const { getCaps } = useModelCaps();
  const clip = useCopyToClipboard();

  $effect(() => {
    untrack(() => {
      fetchData();
    });
  });

  $effect(() => {
    const alive = new Set(combos.map((c) => c.id));
    untrack(() => {
      const next = selectedIds.filter((id) => alive.has(id));
      if (next.length !== selectedIds.length) selectedIds = next;
    });
  });

  let selectedCombos = $derived(combos.filter((c) => selectedIds.includes(c.id)));
  let someSelected = $derived(selectedIds.length > 0);
  let normalizedQuery = $derived(searchQuery.trim().toLowerCase());
  let filteredCombos = $derived(
    normalizedQuery
      ? combos.filter((c) => {
          if (String(c.name || "").toLowerCase().includes(normalizedQuery)) return true;
          return (c.models || []).some((m) => String(m).toLowerCase().includes(normalizedQuery));
        })
      : combos
  );
  let allSelected = $derived(
    filteredCombos.length > 0 && filteredCombos.every((c) => selectedIds.includes(c.id))
  );
  let comboByName = $derived(Object.fromEntries(combos.map((c) => [c.name, c.models])));

  $effect(() => {
    if (selectAllEl) {
      selectAllEl.indeterminate = someSelected && !allSelected;
    }
  });

  function toggleSelect(id) {
    selectedIds = selectedIds.includes(id)
      ? selectedIds.filter((x) => x !== id)
      : [...selectedIds, id];
  }

  function toggleSelectAll() {
    selectedIds = allSelected ? [] : filteredCombos.map((c) => c.id);
  }

  function clearSelection() {
    selectedIds = [];
  }

  async function handleGeneratePresets(source) {
    const label = source === "cursor" ? "Cursor Default" : "Claude Default";
    presetLoading = source;
    try {
      const previewRes = await fetch(`/api/combos/presets?source=${source}`);
      const preview = await previewRes.json();
      if (!previewRes.ok) {
        alert(preview.error || `Failed to preview ${label}`);
        return;
      }

      const toCreate = preview.toCreate ?? (preview.items || []).filter((i) => !i.exists).length;
      const toSkip = preview.toSkip ?? (preview.items || []).filter((i) => i.exists).length;
      const total = (preview.items || []).length;

      if (total === 0) {
        alert(`No ${label} models available to generate.`);
        return;
      }

      if (toCreate === 0) {
        alert(`All ${total} ${label} combos already exist. Nothing to create.`);
        return;
      }

      confirmState = {
        title: `Generate ${label}`,
        message: `Create ${toCreate} combo${toCreate === 1 ? "" : "s"} named like ${source === "cursor" ? "Cursor" : "Claude"} model IDs (seeded with cu/… or cc/…). ${toSkip} already exist and will be skipped. You can edit any combo afterward to add fallbacks.`,
        confirmText: "Generate",
        variant: "primary",
        onConfirm: async () => {
          confirmState = confirmState ? { ...confirmState, loading: true } : null;
          try {
            const res = await fetch("/api/combos/presets", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ source }),
            });
            const data = await res.json();
            if (!res.ok) {
              alert(data.error || `Failed to generate ${label}`);
              return;
            }
            await fetchData();
            confirmState = null;
          } catch (error) {
            console.log(`Error generating ${label}:`, error);
            alert(`Failed to generate ${label}`);
            confirmState = confirmState ? { ...confirmState, loading: false } : null;
          }
        },
      };
    } catch (error) {
      console.log(`Error previewing ${label}:`, error);
      alert(`Failed to preview ${label}`);
    } finally {
      presetLoading = null;
    }
  }

  async function fetchData() {
    try {
      const [combosRes, providersRes, settingsRes] = await Promise.all([
        fetch("/api/combos"),
        fetch("/api/providers"),
        fetch("/api/settings"),
      ]);
      const combosData = await combosRes.json();
      const providersData = await providersRes.json();
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};

      if (combosRes.ok) combos = (combosData.combos || []).filter((c) => !c.kind || c.kind === "llm");
      if (providersRes.ok) {
        activeProviders = (providersData.connections || []).filter((c) => c.isActive !== false);
      }
      comboStrategies = settingsData.comboStrategies || {};
      const rawAdapter = settingsData.capacityAdapter || {};
      const normalized = {};
      for (const cap of CAPACITY_ADAPTER_CAPS) {
        normalized[cap.key] = normalizeCapEntry(rawAdapter[cap.key]);
      }
      capacityAdapter = normalized;
    } catch (error) {
      console.log("Error fetching data:", error);
    } finally {
      loading = false;
    }
  }

  async function handleSetCapacityAdapter(next) {
    capacityAdapter = next;
    try {
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ capacityAdapter: next }),
      });
    } catch (error) {
      console.log("Error updating capacity adapter:", error);
    }
  }

  async function handleCreate(data) {
    try {
      const res = await fetch("/api/combos", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(data),
      });
      if (res.ok) {
        await fetchData();
        showCreateModal = false;
      } else {
        const err = await res.json();
        alert(err.error || translate("Failed to create combo"));
      }
    } catch (error) {
      console.log("Error creating combo:", error);
    }
  }

  async function handleUpdate(id, data) {
    try {
      const res = await fetch(`/api/combos/${id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(data),
      });
      if (res.ok) {
        await fetchData();
        editingCombo = null;
      } else {
        const err = await res.json();
        alert(err.error || translate("Failed to update combo"));
      }
    } catch (error) {
      console.log("Error updating combo:", error);
    }
  }

  function pruneStrategiesForNames(names, base = comboStrategies) {
    const updated = { ...base };
    for (const n of names) delete updated[n];
    return updated;
  }

  async function persistComboStrategies(updated) {
    await fetch("/api/settings", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ comboStrategies: updated }),
    });
    comboStrategies = updated;
  }

  function handleDelete(id) {
    const combo = combos.find((c) => c.id === id);
    confirmState = {
      title: "Delete Combo",
      message: combo ? `${translate("Delete combo")} "${combo.name}"?` : translate("Delete this combo?"),
      onConfirm: async () => {
        confirmState = confirmState ? { ...confirmState, loading: true } : null;
        try {
          const res = await fetch(`/api/combos/${id}`, { method: "DELETE" });
          if (res.ok) {
            if (combo?.name) {
              await persistComboStrategies(pruneStrategiesForNames([combo.name]));
            }
            combos = combos.filter((c) => c.id !== id);
            selectedIds = selectedIds.filter((x) => x !== id);
          }
          confirmState = null;
        } catch (error) {
          console.log("Error deleting combo:", error);
          confirmState = confirmState ? { ...confirmState, loading: false } : null;
        }
      },
    };
  }

  function handleBulkDelete() {
    if (selectedCombos.length === 0) return;
    const count = selectedCombos.length;
    confirmState = {
      title: "Delete Selected Combos",
      message: `${translate("Delete")} ${count} ${translate(count === 1 ? "selected combo" : "selected combos")}? ${translate("This cannot be undone.")}`,
      confirmText: "Delete",
      variant: "danger",
      onConfirm: async () => {
        confirmState = confirmState ? { ...confirmState, loading: true } : null;
        bulkBusy = true;
        try {
          const ids = selectedCombos.map((c) => c.id);
          const names = selectedCombos.map((c) => c.name);
          const results = await Promise.all(
            ids.map((id) => fetch(`/api/combos/${id}`, { method: "DELETE" }))
          );
          const failed = results.filter((r) => !r.ok).length;
          await persistComboStrategies(pruneStrategiesForNames(names));
          combos = combos.filter((c) => !ids.includes(c.id));
          clearSelection();
          confirmState = null;
          if (failed > 0)
            alert(`${translate("Deleted with")} ${failed} ${translate(failed === 1 ? "failure" : "failures")}.`);
        } catch (error) {
          console.log("Error bulk deleting combos:", error);
          alert(translate("Failed to delete selected combos"));
          confirmState = confirmState ? { ...confirmState, loading: false } : null;
        } finally {
          bulkBusy = false;
        }
      },
    };
  }

  async function handleSetComboStrategy(comboName, patch) {
    try {
      const updated = { ...comboStrategies };
      const next = { ...(updated[comboName] || {}), ...patch };
      if (!next.fallbackStrategy || next.fallbackStrategy === "fallback") {
        delete updated[comboName];
      } else {
        updated[comboName] = next;
      }
      await persistComboStrategies(updated);
    } catch (error) {
      console.log("Error updating combo strategy:", error);
    }
  }

  async function handleBulkSetStrategy(strategy) {
    if (selectedCombos.length === 0 || !strategy) return;
    bulkBusy = true;
    try {
      const updated = { ...comboStrategies };
      for (const combo of selectedCombos) {
        if (!strategy || strategy === "fallback") {
          delete updated[combo.name];
        } else {
          updated[combo.name] = {
            ...(updated[combo.name] || {}),
            fallbackStrategy: strategy,
          };
        }
      }
      await persistComboStrategies(updated);
    } catch (error) {
      console.log("Error bulk updating combo strategy:", error);
      alert(translate("Failed to update strategy for selected combos"));
    } finally {
      bulkBusy = false;
    }
  }
</script>

{#if loading}
  <div class="flex flex-col gap-6">
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else}
  <div class="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
    <!-- Header -->
    <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
      <div class="min-w-0">
        <p class="text-sm text-text-muted">
          Group models under one name, then pick a strategy per combo.
        </p>
        <details class="relative mt-2">
          <summary class="inline-flex cursor-pointer list-none items-center gap-1 rounded-full px-2 py-1 text-xs text-text-muted transition-colors hover:bg-surface-2 hover:text-text-main marker:content-none">
            <span class="material-symbols-outlined text-[14px]">info</span>
            Strategy guide
          </summary>
          <div class="absolute left-0 top-full z-50 mt-2 w-[min(22rem,calc(100vw-2rem))] rounded-[14px] border border-border bg-surface p-3 text-xs leading-relaxed shadow-[var(--lg-shadow)]">
            <dl class="flex flex-col gap-2 text-text-muted">
              <div><dt class="font-semibold text-text-main">Fallback</dt><dd>Tries models in order; next on failure.</dd></div>
              <div><dt class="font-semibold text-text-main">Round Robin</dt><dd>Rotates models across requests.</dd></div>
              <div><dt class="font-semibold text-text-main">Smart Router</dt><dd>Picks the best model first; Smart Switch, Strict Lock and Per-Turn preserve cache.</dd></div>
              <div><dt class="font-semibold text-text-main">Fusion</dt><dd>All models in parallel plus a judge; best quality, highest cost.</dd></div>
            </dl>
          </div>
        </details>
        <p class="hidden text-xs text-text-muted mt-3 max-w-2xl">
          <span class="font-medium text-text-main">Cursor / Claude Default</span> create combos named exactly like those clients' model IDs (e.g. <code class="font-mono">composer-2.5</code>, <code class="font-mono">opus</code>), seeded with the matching <code class="font-mono">cu/…</code> or <code class="font-mono">cc/…</code> route so traffic can hit 9router without the prefix.
          {" "}Note: Cursor IDE itself often blocks built-in Composer / Grok from Override OpenAI Base URL ("model does not support custom API"); add them via Cursor's <span class="font-medium text-text-main">Add Custom Model</span> using the combo name, or pick a model Cursor allows through the custom endpoint.
        </p>
      </div>
      <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
        <div class="relative w-full sm:w-64">
          <span class="material-symbols-outlined pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-[18px] text-text-muted">
            search
          </span>
          <input
            type="text"
            value={searchQuery}
            oninput={(e) => (searchQuery = e.currentTarget.value)}
            placeholder="Search combos…"
            aria-label="Search combos"
            class="h-9 w-full rounded-full pl-9 pr-9 text-sm text-text-main lg-inset transition-all duration-150 ease-out placeholder:text-text-muted/70 focus:border-brand-500/40 focus:outline-none focus:ring-2 focus:ring-brand-500/30"
          />
          {#if searchQuery}
            <button
              type="button"
              onclick={() => (searchQuery = "")}
              aria-label="Clear search"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-1 text-text-muted transition-colors hover:text-text-main"
            >
              <span class="material-symbols-outlined text-[16px]">close</span>
            </button>
          {/if}
        </div>
        <Button icon="add" onClick={() => (showCreateModal = true)} className="w-full sm:w-64 whitespace-nowrap">
          Create Combo
        </Button>
        <div class="hidden">
          <Button
            variant="secondary"
            size="sm"
            icon="edit_note"
            loading={presetLoading === "cursor"}
            disabled={!!presetLoading}
            onClick={() => handleGeneratePresets("cursor")}
            className="w-full whitespace-nowrap"
          >
            Cursor Default
          </Button>
          <Button
            variant="secondary"
            size="sm"
            icon="smart_toy"
            loading={presetLoading === "claude"}
            disabled={!!presetLoading}
            onClick={() => handleGeneratePresets("claude")}
            className="w-full whitespace-nowrap"
          >
            Claude Default
          </Button>
        </div>
      </div>
    </div>

    <!-- Combos List -->
    {#if combos.length === 0}
      <Card>
        <div class="text-center py-12">
          <div class="inline-flex items-center justify-center w-16 h-16 rounded-full bg-primary/10 text-primary mb-4">
            <span class="material-symbols-outlined text-[32px]">layers</span>
          </div>
          <p class="text-text-main font-medium mb-1">No combos yet</p>
          <p class="text-sm text-text-muted mb-4">Create model combos with fallback support</p>
          <Button icon="add" onClick={() => (showCreateModal = true)} className="w-full sm:w-auto">
            Create Combo
          </Button>
        </div>
      </Card>
    {:else}
      <div class="flex flex-col gap-3">
        <!-- Selection toolbar -->
        <div class="flex min-w-0 flex-col gap-2 rounded-lg border border-black/5 bg-black/[0.015] px-3 py-2 dark:border-white/5 dark:bg-white/[0.02] sm:flex-row sm:items-center sm:justify-between">
          <label class="flex cursor-pointer items-center gap-2 text-xs text-text-muted hover:text-primary select-none">
            <input
              type="checkbox"
              checked={allSelected}
              bind:this={selectAllEl}
              onchange={toggleSelectAll}
              class="h-3.5 w-3.5 rounded border-gray-300 text-primary focus:ring-primary"
            />
            <span>
              {#if someSelected}
                {selectedIds.length} {translate("selected")}
              {:else}
                {translate("Select all")} ({filteredCombos.length})
              {/if}
            </span>
          </label>

          <div class="flex min-w-0 flex-wrap items-center gap-2">
            {#if normalizedQuery}
              <span class="text-xs text-text-muted">
                {translate("Showing")} {filteredCombos.length}/{combos.length}
              </span>
            {/if}
            {#if someSelected}
              <div class="w-full min-w-[160px] sm:w-[200px]">
                <Select
                  options={STRATEGY_OPTIONS}
                  value=""
                  placeholder="Set strategy…"
                  disabled={bulkBusy}
                  onChange={(e) => {
                    const v = e.target.value;
                    if (v) handleBulkSetStrategy(v);
                  }}
                  selectClassName="py-1.5 text-xs"
                />
              </div>
              <Button
                size="sm"
                variant="danger"
                icon="delete"
                disabled={bulkBusy}
                loading={bulkBusy}
                onClick={handleBulkDelete}
                className="whitespace-nowrap"
              >
                {translate("Delete")} ({selectedIds.length})
              </Button>
              <Button size="sm" variant="ghost" onClick={clearSelection} disabled={bulkBusy}>
                Clear
              </Button>
            {/if}
          </div>
        </div>

        <div class="flex flex-col gap-3">
          {#if filteredCombos.length === 0}
            <Card>
              <div class="text-center py-10">
                <p class="text-text-main font-medium mb-1">{translate("No combos match")} “{searchQuery.trim()}”</p>
                <p class="text-sm text-text-muted mb-4">
                  {translate("Try a shorter query, or clear the search to see all")} {combos.length} {translate("combos.")}
                </p>
                <Button variant="secondary" onClick={() => (searchQuery = "")}>
                  Clear search
                </Button>
              </div>
            </Card>
          {:else}
            {#each filteredCombos as combo (combo.id)}
              <ComboCard
                {combo}
                {getCaps}
                {comboByName}
                {activeProviders}
                copied={clip.copied}
                onCopy={clip.copy}
                onEdit={() => (editingCombo = combo)}
                onDelete={() => handleDelete(combo.id)}
                strategy={comboStrategies[combo.name] || {}}
                onSetStrategy={(patch) => handleSetComboStrategy(combo.name, patch)}
                selected={selectedIds.includes(combo.id)}
                onToggleSelect={() => toggleSelect(combo.id)}
              />
            {/each}
          {/if}
        </div>
      </div>
    {/if}

    <!-- Capacity Adapter -->
    <div class="flex flex-col gap-3">
      <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <div class="min-w-0">
          <p class="text-sm font-medium">Vision Adapter</p>
          <p class="text-xs text-text-muted mt-0.5">
            Your model can't read image/audio? Auto-switches to a model in the pool below.
          </p>
        </div>
      </div>
      <div class="flex flex-col gap-4">
        {#each CAPACITY_ADAPTER_CAPS as cap (cap.key)}
          <CapacityAdapterCap
            {cap}
            entry={capacityAdapter[cap.key] || EMPTY_CAP_ENTRY}
            onChange={(entry) => handleSetCapacityAdapter({ ...capacityAdapter, [cap.key]: entry })}
            {activeProviders}
            {getCaps}
          />
        {/each}
      </div>
    </div>

    {#if showCreateModal}
      <ComboEditModal
        isOpen={showCreateModal}
        onClose={() => (showCreateModal = false)}
        onSave={handleCreate}
        {activeProviders}
      />
    {/if}

    {#if editingCombo}
      <ComboEditModal
        isOpen={!!editingCombo}
        combo={editingCombo}
        onClose={() => (editingCombo = null)}
        onSave={(data) => handleUpdate(editingCombo.id, data)}
        {activeProviders}
      />
    {/if}

    <ConfirmModal
      isOpen={!!confirmState}
      onClose={() => !confirmState?.loading && (confirmState = null)}
      onConfirm={confirmState?.onConfirm}
      title={confirmState?.title || "Confirm"}
      message={confirmState?.message}
      confirmText={confirmState?.confirmText || "Confirm"}
      variant={confirmState?.variant || "danger"}
      loading={!!confirmState?.loading}
    />
  </div>
{/if}
