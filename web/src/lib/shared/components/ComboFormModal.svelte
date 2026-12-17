<script>
  import Modal from "./Modal.svelte";
  import Input from "./Input.svelte";
  import Button from "./Button.svelte";
  import ModelSelectModal from "./ModelSelectModal.svelte";
  import ComboFormModelItem from "./ComboFormModelItem.svelte";
  import { translate } from "$lib/i18n/runtime";

  const VALID_NAME_REGEX = /^[a-zA-Z0-9_.\-]+$/;

  let {
    isOpen = false,
    combo = null,
    onClose,
    onSave,
    activeProviders,
    kindFilter = null,
    forcePrefix = "",
    title,
  } = $props();

  let name = $state("");
  let models = $state([]);
  let showModelSelect = $state(false);
  let saving = $state(false);
  let nameError = $state("");
  let modelAliases = $state({});

  $effect(() => {
    const initialName = combo?.name
      ? forcePrefix && combo.name.startsWith(forcePrefix)
        ? combo.name.slice(forcePrefix.length)
        : combo.name
      : "";
    name = initialName;
    models = combo?.models ? [...combo.models] : [];
    nameError = "";
  });

  $effect(() => {
    if (!isOpen) return;
    fetch("/api/models/alias")
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (d) modelAliases = d.aliases || {};
      })
      .catch(() => {});
  });

  function validateName(value) {
    if (!value.trim()) {
      nameError = "Name is required";
      return false;
    }
    const full = forcePrefix + value;
    if (!VALID_NAME_REGEX.test(full)) {
      nameError = "Only letters, numbers, -, _ and . allowed";
      return false;
    }
    nameError = "";
    return true;
  }

  function handleNameChange(e) {
    let value = e.target.value;
    if (forcePrefix && value.startsWith(forcePrefix)) value = value.slice(forcePrefix.length);
    name = value;
    if (value) validateName(value);
    else nameError = "";
  }

  function handleAddModel(model) {
    if (!models.includes(model.value)) models = [...models, model.value];
  }

  function handleDeselectModel(model) {
    models = models.filter((m) => m !== model.value);
  }

  function handleRemoveModel(i) {
    models = models.filter((_, idx) => idx !== i);
  }

  function handleMoveUp(i) {
    if (i === 0) return;
    const a = [...models];
    [a[i - 1], a[i]] = [a[i], a[i - 1]];
    models = a;
  }

  function handleMoveDown(i) {
    if (i === models.length - 1) return;
    const a = [...models];
    [a[i], a[i + 1]] = [a[i + 1], a[i]];
    models = a;
  }

  async function handleSave() {
    if (!validateName(name)) return;
    saving = true;
    await onSave?.({ name: forcePrefix + name.trim(), models });
    saving = false;
  }

  let isEdit = $derived(!!combo);
</script>

<Modal {isOpen} {onClose} title={title || (isEdit ? "Edit Combo" : "Create Combo")}>
  <div class="flex flex-col gap-3">
    <div>
      {#if forcePrefix}
        <label class="text-sm font-medium mb-1 block">Combo Name</label>
        <div class="flex items-stretch">
          <span class="inline-flex items-center px-2 rounded-l border border-r-0 border-black/10 dark:border-white/10 bg-black/[0.04] dark:bg-white/[0.04] text-text-muted font-mono text-sm">{forcePrefix}</span>
          <input
            value={name}
            oninput={handleNameChange}
            placeholder="my-combo"
            class="flex-1 min-w-0 rounded-r border border-black/10 dark:border-white/10 bg-white dark:bg-black/20 px-2 py-1.5 font-mono text-sm outline-none focus:border-primary"
          />
        </div>
        {#if nameError}
          <p class="text-[11px] text-red-500 mt-0.5">{nameError}</p>
        {/if}
      {:else}
        <Input label="Combo Name" value={name} onChange={handleNameChange} placeholder="my-combo" error={nameError} />
      {/if}
      <p class="text-[10px] text-text-muted mt-0.5">
        {forcePrefix ? `${translate("Auto-prefixed with")} "${forcePrefix}". ` : ""}{translate("Only letters, numbers, -, _ and . allowed")}
      </p>
    </div>

    <div>
      <label class="text-sm font-medium mb-1.5 block">Models</label>
      {#if models.length === 0}
        <div class="text-center py-4 border border-dashed border-black/10 dark:border-white/10 rounded-lg bg-black/[0.01] dark:bg-white/[0.01]">
          <span class="material-symbols-outlined text-text-muted text-xl mb-1">layers</span>
          <p class="text-xs text-text-muted">No models added yet</p>
        </div>
      {:else}
        <div class="flex max-h-[55vh] min-w-0 flex-col gap-1 overflow-y-auto sm:max-h-[350px]">
          {#each models as model, index (index)}
            <ComboFormModelItem
              {index}
              {model}
              isFirst={index === 0}
              isLast={index === models.length - 1}
              onEdit={(v) => {
                const a = [...models];
                a[index] = v;
                models = a;
              }}
              onMoveUp={() => handleMoveUp(index)}
              onMoveDown={() => handleMoveDown(index)}
              onRemove={() => handleRemoveModel(index)}
            />
          {/each}
        </div>
      {/if}
      <button
        type="button"
        onclick={() => (showModelSelect = true)}
        class="w-full mt-2 py-2 border border-dashed border-black/10 dark:border-white/10 rounded-lg text-xs text-primary font-medium hover:text-primary hover:border-brand-500/50 transition-colors flex items-center justify-center gap-1"
      >
        <span class="material-symbols-outlined text-[16px]">add</span>
        Add Model
      </button>
    </div>

    <div class="flex flex-col gap-2 pt-1 sm:flex-row">
      <Button onClick={onClose} variant="ghost" fullWidth size="sm">Cancel</Button>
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
    onSelectBatch={(items) => {
      const vals = items.map((m) => m?.value || m?.name || m).filter(Boolean);
      models = [...new Set([...models, ...vals])];
    }}
    onDeselectBatch={(items) => {
      const vals = new Set(items.map((m) => m?.value || m?.name || m).filter(Boolean));
      models = models.filter((m) => !vals.has(m));
    }}
    {activeProviders}
    {modelAliases}
    title="Add Model to Combo"
    {kindFilter}
    addedModelValues={models}
    closeOnSelect={false}
  />
{/if}
