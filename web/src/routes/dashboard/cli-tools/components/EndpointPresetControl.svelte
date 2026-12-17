<script>
  import { onMount } from "svelte";

  const STORAGE_KEY = "9router.cliToolEndpointPresets";

  function maskApiKey(apiKey) {
    if (!apiKey) return "No API key";
    if (apiKey.length <= 12) return `${apiKey.slice(0, 4)}...`;
    return `${apiKey.slice(0, 8)}...${apiKey.slice(-4)}`;
  }

  function normalizePresets(value) {
    if (!Array.isArray(value)) return [];
    return value.filter((preset) => preset?.name && preset?.baseUrl && preset?.apiKey);
  }

  function readPresets() {
    if (typeof window === "undefined") return [];
    try {
      return normalizePresets(JSON.parse(window.localStorage.getItem(STORAGE_KEY) || "[]"));
    } catch {
      return [];
    }
  }

  function writePresets(presets) {
    if (typeof window === "undefined") return;
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(normalizePresets(presets)));
  }

  let {
    baseUrl,
    apiKey,
    onBaseUrlChange,
    onApiKeyChange,
  } = $props();

  let presets = $state([]);
  let selectedName = $state("");

  onMount(() => {
    presets = readPresets();
  });

  const selectedPreset = $derived(
    presets.find((preset) => preset.name === selectedName) || null
  );

  const handleSelect = (name) => {
    selectedName = name;
    const preset = presets.find((item) => item.name === name);
    if (!preset) return;
    onBaseUrlChange(preset.baseUrl);
    onApiKeyChange(preset.apiKey);
  };

  const handleSave = () => {
    const trimmedBaseUrl = (baseUrl || "").trim();
    const trimmedApiKey = (apiKey || "").trim();
    if (!trimmedBaseUrl || !trimmedApiKey) return;

    let defaultName = selectedPreset?.name || trimmedBaseUrl;
    try {
      defaultName = selectedPreset?.name || new URL(trimmedBaseUrl).host;
    } catch {
      defaultName = selectedPreset?.name || trimmedBaseUrl;
    }
    const name = window.prompt("Preset name", defaultName);
    if (!name?.trim()) return;

    const nextPreset = { name: name.trim(), baseUrl: trimmedBaseUrl, apiKey: trimmedApiKey };
    const nextPresets = [
      ...presets.filter((preset) => preset.name !== nextPreset.name),
      nextPreset,
    ].sort((a, b) => a.name.localeCompare(b.name));

    presets = nextPresets;
    selectedName = nextPreset.name;
    writePresets(nextPresets);
  };

  const handleDelete = () => {
    if (!selectedPreset) return;
    const nextPresets = presets.filter((preset) => preset.name !== selectedPreset.name);
    presets = nextPresets;
    selectedName = "";
    writePresets(nextPresets);
  };
</script>

<div class="flex items-center gap-2">
  <span class="w-32 shrink-0 text-sm font-semibold text-text-main text-right">Preset</span>
  <span class="material-symbols-outlined text-text-muted text-[14px]">arrow_forward</span>
  <select
    value={selectedName}
    onchange={(event) => handleSelect(event.currentTarget.value)}
    class="h-9 min-w-0 flex-1 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
  >
    <option value="">Manual / current endpoint</option>
    {#each presets as preset (preset.name)}
      <option value={preset.name}>
        {preset.name} - {preset.baseUrl} ({maskApiKey(preset.apiKey)})
      </option>
    {/each}
  </select>
  <button
    type="button"
    onclick={handleSave}
    disabled={!baseUrl || !apiKey}
    class="h-9 rounded-full px-3 border text-xs lg-inset text-text-main hover:border-brand-500 disabled:opacity-50 disabled:cursor-not-allowed shrink-0"
    title="Save current Base URL and API key as a browser-local preset"
  >
    Save
  </button>
  {#if selectedPreset}
    <button
      type="button"
      onclick={handleDelete}
      class="p-1 text-text-muted hover:text-red-500 rounded transition-colors"
      title="Delete selected preset"
    >
      <span class="material-symbols-outlined text-[14px]">delete</span>
    </button>
  {/if}
</div>
