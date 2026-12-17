<script>
  import { Button, ModelSelectModal, SegmentedControl } from "$lib/shared/components";
  import { portal } from "$lib/shared/utils/portal";
  import { updateSelection } from "./keyAccessDraft";
  import styles from "./KeyEditor.module.css";

  const SCOPES = [
    { value: "all", label: "All models" },
    { value: "selected", label: "Selected only" },
  ];

  let { access, onChange, pickerOpen = false, setPickerOpen } = $props();

  let activeProviders = $state([]);
  let modelAliases = $state({});

  async function openPicker() {
    setPickerOpen?.(true);
    try {
      const [providersRes, aliasRes] = await Promise.all([
        fetch("/api/providers"),
        fetch("/api/models/alias"),
      ]);
      if (providersRes.ok) activeProviders = (await providersRes.json()).connections || [];
      if (aliasRes.ok) modelAliases = (await aliasRes.json()).aliases || {};
    } catch (error) {
      console.log("Error loading picker data:", error);
    }
  }

  function select(models, selected) {
    onChange?.({ restricted: true, allow: updateSelection(access.allow, models, selected) });
  }
</script>

<div class="flex flex-col gap-3 border-t border-border pt-4" data-testid="key-access">
  <div class="flex flex-wrap items-center justify-between gap-2">
    <span class="text-sm font-medium text-text-main">Model access</span>
    <SegmentedControl
      size="sm"
      ariaLabel="Model access"
      options={SCOPES}
      value={access.restricted ? "selected" : "all"}
      onChange={(scope) => onChange?.({ ...access, restricted: scope === "selected" })}
      className={styles.segments}
    />
  </div>
  {#if access.restricted}
    <div class="flex flex-wrap items-center gap-1.5">
      {#if access.allow.length === 0}
        <p role="status" class="w-full text-xs text-warning">
          No combos or models selected. This key will not be able to make requests.
        </p>
      {/if}
      {#each access.allow as entry (entry)}
        <span class="flex max-w-full items-center gap-1 rounded-xl bg-brand-500/10 pl-2.5 font-mono text-xs text-text-main">
          <span class="break-all">{entry}</span>
          <button
            type="button"
            onclick={() => select([{ value: entry }], false)}
            class="grid size-7 shrink-0 place-items-center rounded-full text-text-muted hover:text-danger"
            aria-label={`Remove ${entry}`}
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[16px]">close</span>
          </button>
        </span>
      {/each}
      <Button size="sm" variant="secondary" icon="add" onClick={openPicker}>
        Add combo or model
      </Button>
    </div>
  {/if}

  {#if pickerOpen}
    <div use:portal>
      <ModelSelectModal
        isOpen={true}
        onClose={() => setPickerOpen?.(false)}
        onSelect={(model) => select([model], true)}
        onDeselect={(model) => select([model], false)}
        onSelectBatch={(models) => select(models, true)}
        onDeselectBatch={(models) => select(models, false)}
        {activeProviders}
        {modelAliases}
        title="Allowed combos and models"
        addedModelValues={access.allow}
        closeOnSelect={false}
      />
    </div>
  {/if}
</div>
