<script>
  import { untrack } from "svelte";
  import { dndzone } from "svelte-dnd-action";
  import { Modal, Input, Button, ModelSelectModal } from "$lib/shared/components";

  const VALID_NAME_REGEX = /^[a-zA-Z0-9_.\-]+$/;

  let { isOpen = false, combo = null, onClose, onSave, activeProviders, kindFilter = null } = $props();

  let name = $state("");
  let items = $state([]);
  let showModelSelect = $state(false);
  let saving = $state(false);
  let nameError = $state("");
  let modelAliases = $state({});
  let editingId = $state(null);
  let editDraft = $state("");
  let nextUid = 1;

  function makeItems(list) {
    return (list || []).map((model) => ({ id: `item-${nextUid++}`, model }));
  }

  $effect(() => {
    const c = combo;
    untrack(() => {
      name = c?.name || "";
      items = makeItems(c?.models || []);
      nameError = "";
      editingId = null;
    });
  });

  $effect(() => {
    if (!isOpen) return;
    untrack(() => {
      fetch("/api/models/alias")
        .then((r) => (r.ok ? r.json() : null))
        .then((d) => {
          if (d) modelAliases = d.aliases || {};
        })
        .catch((err) => console.error("Error fetching modal data:", err));
    });
  });

  let models = $derived(items.map((x) => x.model));
  let isEdit = $derived(!!combo);

  function autofocus(node) {
    node.focus();
  }

  function validateName(value) {
    if (!value.trim()) {
      nameError = "Name is required";
      return false;
    }
    if (!VALID_NAME_REGEX.test(value)) {
      nameError = "Only letters, numbers, -, _ and . allowed";
      return false;
    }
    nameError = "";
    return true;
  }

  function handleNameChange(e) {
    const value = e.target.value;
    name = value;
    if (value) validateName(value);
    else nameError = "";
  }

  function handleAddModel(model) {
    if (!models.includes(model.value)) {
      items = [...items, { id: `item-${nextUid++}`, model: model.value }];
    }
  }

  function handleDeselectModel(model) {
    items = items.filter((m) => m.model !== model.value);
  }

  function handleRemoveModel(index) {
    items = items.filter((_, i) => i !== index);
  }

  function handleMoveUp(index) {
    if (index === 0) return;
    const next = [...items];
    [next[index - 1], next[index]] = [next[index], next[index - 1]];
    items = next;
  }

  function handleMoveDown(index) {
    if (index === items.length - 1) return;
    const next = [...items];
    [next[index], next[index + 1]] = [next[index + 1], next[index]];
    items = next;
  }

  function startEdit(item) {
    editingId = item.id;
    editDraft = item.model;
  }

  function commitEdit(index) {
    const trimmed = editDraft.trim();
    if (trimmed && trimmed !== items[index]?.model) {
      const updated = [...items];
      updated[index] = { ...updated[index], model: trimmed };
      items = updated;
    }
    editingId = null;
  }

  function handleDndConsider(e) {
    items = e.detail.items;
  }

  function handleDndFinalize(e) {
    items = e.detail.items;
  }

  async function handleSave() {
    if (!validateName(name)) return;
    saving = true;
    await onSave?.({ name: name.trim(), models });
    saving = false;
  }
</script>

<Modal {isOpen} {onClose} title={isEdit ? "Edit Combo" : "Create Combo"}>
  <div class="flex flex-col gap-3">
    <div>
      <Input
        label="Combo Name"
        value={name}
        onChange={handleNameChange}
        placeholder="my-combo"
        error={nameError}
      />
      <p class="text-[10px] text-text-muted mt-0.5">
        Only letters, numbers, -, _ and . allowed
      </p>
    </div>

    <div>
      <label class="text-sm font-medium mb-1.5 block">Models</label>

      {#if items.length === 0}
        <div class="text-center py-4 border border-dashed border-black/10 dark:border-white/10 rounded-lg bg-black/[0.01] dark:bg-white/[0.01]">
          <span class="material-symbols-outlined text-text-muted text-xl mb-1">layers</span>
          <p class="text-xs text-text-muted">No models added yet</p>
        </div>
      {:else}
        <div
          use:dndzone={{ items, flipDurationMs: 120, dropTargetStyle: {} }}
          onconsider={handleDndConsider}
          onfinalize={handleDndFinalize}
          class="flex max-h-[55vh] min-w-0 flex-col gap-1 overflow-y-auto sm:max-h-[350px]"
        >
          {#each items as item, index (item.id)}
            <div class="group flex min-w-0 items-center gap-1.5 rounded-md px-2 py-1 bg-black/[0.02] hover:bg-black/[0.04] dark:bg-white/[0.02] dark:hover:bg-white/[0.04] transition-colors">
              <button
                type="button"
                class="cursor-grab touch-none p-0.5 rounded text-text-muted hover:text-primary active:cursor-grabbing shrink-0"
                title="Drag to reorder"
              >
                <svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor">
                  <circle cx="9" cy="4" r="2" /><circle cx="15" cy="4" r="2" />
                  <circle cx="9" cy="12" r="2" /><circle cx="15" cy="12" r="2" />
                  <circle cx="9" cy="20" r="2" /><circle cx="15" cy="20" r="2" />
                </svg>
              </button>

              <span class="text-[10px] font-medium text-text-muted w-3 text-center shrink-0">{index + 1}</span>

              {#if editingId === item.id}
                <input
                  use:autofocus
                  value={editDraft}
                  oninput={(e) => (editDraft = e.currentTarget.value)}
                  onblur={() => commitEdit(index)}
                  onkeydown={(e) => {
                    if (e.key === "Enter") commitEdit(index);
                    if (e.key === "Escape") editingId = null;
                  }}
                  class="min-w-0 flex-1 rounded border border-primary/40 bg-white px-1.5 py-0.5 font-mono text-xs text-text-main outline-none dark:bg-black/20"
                />
              {:else}
                <!-- svelte-ignore a11y_click_events_have_key_events -->
                <!-- svelte-ignore a11y_no_static_element_interactions -->
                <div
                  class="min-w-0 flex-1 cursor-text truncate rounded px-1.5 py-0.5 font-mono text-xs text-text-main hover:bg-black/5 dark:hover:bg-white/5"
                  onclick={() => startEdit(item)}
                  title="Click to edit"
                >
                  {item.model}
                </div>
              {/if}

              <div class="flex shrink-0 items-center gap-0.5">
                <button
                  type="button"
                  onclick={() => handleMoveUp(index)}
                  disabled={index === 0}
                  class={`p-0.5 rounded ${index === 0 ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
                  title="Move up"
                >
                  <span class="material-symbols-outlined text-[12px]">arrow_upward</span>
                </button>
                <button
                  type="button"
                  onclick={() => handleMoveDown(index)}
                  disabled={index === items.length - 1}
                  class={`p-0.5 rounded ${index === items.length - 1 ? "text-text-muted/20 cursor-not-allowed" : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"}`}
                  title="Move down"
                >
                  <span class="material-symbols-outlined text-[12px]">arrow_downward</span>
                </button>
              </div>

              <button
                type="button"
                onclick={() => handleRemoveModel(index)}
                class="p-0.5 hover:bg-red-500/10 rounded text-text-muted hover:text-red-500 transition-all"
                title="Remove"
              >
                <span class="material-symbols-outlined text-[12px]">close</span>
              </button>
            </div>
          {/each}
        </div>
      {/if}

      <button
        type="button"
        onclick={() => (showModelSelect = true)}
        class="w-full mt-2 py-2 border border-dashed border-black/10 dark:border-white/10 rounded-lg text-xs text-primary font-medium hover:text-primary hover:border-primary/50 transition-colors flex items-center justify-center gap-1"
      >
        <span class="material-symbols-outlined text-[16px]">add</span>
        Add Model
      </button>
    </div>

    <div class="flex flex-col gap-2 pt-1 sm:flex-row">
      <Button onClick={onClose} variant="ghost" fullWidth size="sm">
        Cancel
      </Button>
      <Button onClick={handleSave} fullWidth size="sm" disabled={!name.trim() || !!nameError || saving}>
        {saving ? "Saving..." : isEdit ? "Save" : "Create"}
      </Button>
    </div>
  </div>
</Modal>

{#if showModelSelect}
  <ModelSelectModal
    isOpen={showModelSelect}
    onClose={() => (showModelSelect = false)}
    onSelect={handleAddModel}
    onDeselect={handleDeselectModel}
    {activeProviders}
    {modelAliases}
    title="Add Model to Combo"
    {kindFilter}
    addedModelValues={models}
    closeOnSelect={false}
  />
{/if}
