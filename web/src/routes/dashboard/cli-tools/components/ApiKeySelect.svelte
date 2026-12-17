<script>
  import { onMount } from "svelte";
  import { Modal, Button } from "$lib/shared/components";
  import { readKeyPresets, deleteKeyPreset, subscribeKeyPresets } from "./cliEndpointPresets";

  let {
    value,
    onChange,
    apiKeys = [],
    class: classProp = "",
    className = "",
    cloudEnabled = undefined,
  } = $props();

  let savedKeys = $state([]);
  let pickerOpen = $state(false);
  let draftKey = $state("");
  let showDraft = $state(false);

  onMount(() => {
    const sync = () => {
      savedKeys = readKeyPresets();
    };
    sync();
    return subscribeKeyPresets(sync);
  });

  $effect(() => {
    if (pickerOpen) {
      draftKey = "";
      showDraft = false;
    }
  });

  const mask = (key) => {
    if (!key) return "";
    return key.length <= 12 ? "••••" : `${key.slice(0, 6)}…${key.slice(-4)}`;
  };

  const selected = $derived(
    apiKeys.find((key) => key.key === value) || savedKeys.find((preset) => preset.key === value)
  );
  const selectedLabel = $derived(
    value
      ? selected?.name
        ? `${selected.name} · ${mask(value)}`
        : mask(value)
      : "Select API key"
  );

  const choose = (key) => {
    onChange(key);
    pickerOpen = false;
  };

  const useCustom = () => {
    const key = draftKey.trim();
    if (key) choose(key);
  };

  const removeSaved = (name) => {
    deleteKeyPreset(name);
    if (savedKeys.some((preset) => preset.name === name && preset.key === value)) {
      onChange("");
    }
  };
</script>

<div class={classProp || className}>
  <button
    type="button"
    onclick={() => (pickerOpen = true)}
    aria-haspopup="dialog"
    aria-expanded={pickerOpen}
    aria-label={`API key: ${selectedLabel}`}
    class="flex h-9 w-full min-w-0 items-center justify-between gap-2 rounded-full px-3 text-left text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
  >
    <span class={`min-w-0 truncate font-mono ${value ? "" : "text-text-muted"}`}>
      {selectedLabel}
    </span>
    <span class="material-symbols-outlined shrink-0 text-text-muted" style="font-size: 14px;">expand_more</span>
  </button>

  <Modal isOpen={pickerOpen} onClose={() => (pickerOpen = false)} title="Select API Key" size="md">
    <div class="flex flex-col gap-1.5">
      {#each apiKeys as key (key.key)}
        <button
          type="button"
          onclick={() => choose(key.key)}
          aria-pressed={value === key.key}
          class={`flex items-center justify-between gap-2 rounded-xl px-3 py-2 text-left text-xs transition-colors ${
            value === key.key ? "bg-primary/10 text-primary" : "text-text-main hover:bg-surface-2"
          }`}
        >
          <span class="min-w-0 truncate font-mono">{key.name ? `${key.name} · ` : ""}{mask(key.key)}</span>
          {#if value === key.key}
            <span class="material-symbols-outlined text-[16px]">check</span>
          {/if}
        </button>
      {/each}

      {#each savedKeys as preset (preset.name)}
        <div class="flex items-center gap-1">
          <button
            type="button"
            onclick={() => choose(preset.key)}
            aria-pressed={value === preset.key}
            class={`flex min-w-0 flex-1 items-center justify-between gap-2 rounded-xl px-3 py-2 text-left text-xs transition-colors ${
              value === preset.key ? "bg-primary/10 text-primary" : "text-text-main hover:bg-surface-2"
            }`}
          >
            <span class="min-w-0 truncate font-mono">{preset.name ? `${preset.name} · ` : ""}{mask(preset.key)}</span>
            {#if value === preset.key}
              <span class="material-symbols-outlined text-[16px]">check</span>
            {/if}
          </button>
          <button
            type="button"
            onclick={() => removeSaved(preset.name)}
            title="Delete saved key"
            aria-label="Delete saved key"
            class="flex size-8 shrink-0 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
          >
            <span class="material-symbols-outlined" style="font-size: 16px;">delete</span>
          </button>
        </div>
      {/each}

      {#if apiKeys.length === 0 && savedKeys.length === 0}
        <p class="px-1 py-1 text-xs text-text-muted">No saved keys yet — paste a custom key below.</p>
      {/if}

      <div class="mt-2 rounded-2xl border border-border bg-surface-2/50 p-3">
        <p class="text-xs font-medium text-text-main">Use a custom key</p>
        <p id="custom-key-help" class="mt-0.5 text-xs text-text-muted">Paste a key that is not in the list.</p>
        <div class="mt-2 flex items-center gap-2">
          <div class="relative min-w-0 flex-1">
            <input
              type={showDraft ? "text" : "password"}
              value={draftKey}
              oninput={(event) => (draftKey = event.currentTarget.value)}
              onkeydown={(event) => { if (event.key === "Enter") useCustom(); }}
              placeholder="sk-..."
              aria-label="Custom API key"
              aria-describedby="custom-key-help"
              autocomplete="off"
              spellcheck={false}
              class="h-9 w-full rounded-full pl-3 pr-10 font-mono text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
            />
            <button
              type="button"
              onclick={() => (showDraft = !showDraft)}
              aria-label={showDraft ? "Hide custom API key" : "Show custom API key"}
              class="absolute right-1 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/5 hover:text-text-main dark:hover:bg-white/8"
            >
              <span class="material-symbols-outlined" style="font-size: 16px;">{showDraft ? "visibility_off" : "visibility"}</span>
            </button>
          </div>
          <Button size="sm" onclick={useCustom} disabled={!draftKey.trim()}>
            Use key
          </Button>
        </div>
      </div>
    </div>
  </Modal>
</div>
