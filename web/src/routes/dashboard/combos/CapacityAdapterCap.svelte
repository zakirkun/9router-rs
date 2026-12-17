<script>
  import { Card, Button, ModelSelectModal, CapacityBadges, Toggle } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  const DEFAULT_FALLBACK_MODEL = "oc/mimo-v2.6-flash-free";

  let { cap, entry, onChange, activeProviders, getCaps } = $props();

  let showModelSelect = $state(false);
  let enabled = $derived(entry.enabled);
  let roundRobin = $derived(entry.roundRobin);
  let models = $derived(entry.models || []);

  function patch(p) {
    onChange?.({ ...entry, ...p });
  }

  function handleAdd(model) {
    const value = model?.value || model?.name || model;
    if (!value || models.includes(value)) return;
    patch({ models: [...models, value] });
  }

  function handleDeselect(model) {
    const value = model?.value || model?.name || model;
    const next = models.filter((m) => m !== value);
    patch({ models: next.length === 0 ? [DEFAULT_FALLBACK_MODEL] : next });
  }

  function handleRemove(index) {
    const next = models.filter((_, i) => i !== index);
    patch({ models: next.length === 0 ? [DEFAULT_FALLBACK_MODEL] : next });
  }

  function handleMove(index, delta) {
    const target = index + delta;
    if (target < 0 || target >= models.length) return;
    const next = [...models];
    [next[index], next[target]] = [next[target], next[index]];
    patch({ models: next });
  }
</script>

<Card padding="sm" class={`group ${!enabled ? "opacity-50" : ""}`}>
  <div class="flex min-w-0 flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
    <div class="flex min-w-0 flex-1 items-start gap-2.5 sm:items-center">
      <Toggle
        checked={enabled}
        onChange={(v) => patch({ enabled: v })}
        aria-label={`${translate("Enable")} ${cap.label} ${translate("adapter")}`}
      />
      <div class="size-8 rounded-lg bg-primary/10 flex items-center justify-center shrink-0">
        <span class="material-symbols-outlined text-primary text-[18px]">{cap.icon}</span>
      </div>
      <div class="min-w-0 flex-1">
        <div class="flex items-center gap-1.5">
          <code class="font-mono text-sm font-medium">{cap.label}</code>
          <span class="text-[10px] text-text-muted">— {cap.desc}</span>
        </div>
      </div>
    </div>

    <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center sm:gap-3 sm:shrink-0">
      <label class="flex items-center gap-1.5 text-xs text-text-muted cursor-pointer select-none">
        <Toggle
          checked={roundRobin}
          onChange={(v) => patch({ roundRobin: v })}
          disabled={!enabled}
          aria-label={`Round-robin ${cap.label} adapter`}
        />
        <span>Round</span>
      </label>
      <Button
        icon="add"
        variant="ghost"
        size="sm"
        onClick={() => (showModelSelect = true)}
        disabled={!enabled}
        title={`${translate("Add")} ${cap.label} ${translate("model")}`}
      >
        Add Model
      </Button>
    </div>
  </div>

  {#if models.length === 0}
    <div class="mt-3 py-2 text-center text-xs text-text-muted italic">
      {translate("No models in pool (will fallback to")} {DEFAULT_FALLBACK_MODEL})
    </div>
  {:else}
    <div class="mt-3 overflow-hidden rounded-lg border border-border/50">
      <table class="w-full text-left text-xs">
        <thead>
          <tr class="border-b border-border/40 bg-black/[0.02] text-text-muted dark:bg-white/[0.02]">
            <th class="w-12 px-3 py-1.5 font-medium text-center">#</th>
            <th class="px-3 py-1.5 font-medium">Model</th>
            <th class="w-24 px-3 py-1.5 font-medium text-center">Order</th>
            <th class="w-12 px-3 py-1.5 font-medium text-right"></th>
          </tr>
        </thead>
        <tbody class="divide-y divide-border/30 font-mono">
          {#each models as model, index (`${model}-${index}`)}
            <tr class="hover:bg-black/[0.02] dark:hover:bg-white/[0.02] transition-colors">
              <td class="px-3 py-2 text-center text-text-muted text-[11px] font-sans">
                #{index + 1}
              </td>
              <td class="px-3 py-2 text-text-main">
                <div class="flex items-center gap-1.5 flex-wrap">
                  <span class="truncate">{model}</span>
                  <CapacityBadges caps={getCaps?.(model)} />
                  {#if model === DEFAULT_FALLBACK_MODEL}
                    <span class="rounded bg-emerald-500/10 px-1.5 py-0.5 font-sans text-[10px] font-medium text-emerald-700 dark:text-emerald-400">
                      free default
                    </span>
                  {/if}
                </div>
              </td>
              <td class="px-3 py-2 text-center">
                <div class="inline-flex items-center gap-1">
                  <button
                    type="button"
                    onclick={() => handleMove(index, -1)}
                    disabled={!enabled || index === 0}
                    class={`p-1 rounded transition-colors ${
                      !enabled || index === 0
                        ? "text-text-muted/20 cursor-not-allowed"
                        : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"
                    }`}
                    title="Move up"
                  >
                    <span class="material-symbols-outlined text-[16px] leading-none">arrow_upward</span>
                  </button>
                  <button
                    type="button"
                    onclick={() => handleMove(index, 1)}
                    disabled={!enabled || index === models.length - 1}
                    class={`p-1 rounded transition-colors ${
                      !enabled || index === models.length - 1
                        ? "text-text-muted/20 cursor-not-allowed"
                        : "text-text-muted hover:text-primary hover:bg-black/5 dark:hover:bg-white/5"
                    }`}
                    title="Move down"
                  >
                    <span class="material-symbols-outlined text-[16px] leading-none">arrow_downward</span>
                  </button>
                </div>
              </td>
              <td class="px-3 py-2 text-right">
                <button
                  type="button"
                  onclick={() => handleRemove(index)}
                  disabled={!enabled}
                  class={`p-1 rounded transition-colors ${
                    !enabled
                      ? "text-text-muted/20 cursor-not-allowed"
                      : "text-text-muted hover:text-red-500 hover:bg-red-500/10"
                  }`}
                  title="Remove model"
                >
                  <span class="material-symbols-outlined text-[16px] leading-none">close</span>
                </button>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}

  {#if showModelSelect}
    <ModelSelectModal
      isOpen={showModelSelect}
      onClose={() => (showModelSelect = false)}
      onSelect={handleAdd}
      onDeselect={handleDeselect}
      {activeProviders}
      title={`Add ${cap.label} Model`}
      addedModelValues={models}
      capFilter={cap.key}
      closeOnSelect={false}
    />
  {/if}
</Card>
