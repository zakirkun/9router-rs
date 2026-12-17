<script>
  import { onMount, untrack } from "svelte";
  import { Modal, Button } from "$lib/shared/components";
  import { UPDATER_CONFIG } from "$lib/shared/constants/config";
  import { readPresets, deletePreset, subscribePresets, stripSlash } from "./cliEndpointPresets";

  const ensureV1 = (url) => {
    const trimmed = (url || "").replace(/\/+$/, "");
    if (!trimmed) return "";
    return /\/v1$/.test(trimmed) ? trimmed : `${trimmed}/v1`;
  };

  const normalizeUrl = (url, withV1) => (withV1 ? ensureV1(url) : stripSlash(url));

  const buildOptions = ({ requiresExternalUrl, tunnelEnabled, tunnelPublicUrl, tailscaleEnabled, tailscaleUrl, cloudEnabled, cloudUrl, savedPresets, withV1 }) => {
    const opts = [];
    const wrap = (url) => normalizeUrl(url, withV1);
    if (!requiresExternalUrl) {
      const localUrl = wrap(`http://127.0.0.1:${UPDATER_CONFIG.appPort}`);
      opts.push({ value: "local", label: localUrl, url: localUrl });
    }
    if (tunnelEnabled && tunnelPublicUrl) {
      const u = wrap(tunnelPublicUrl);
      opts.push({ value: "tunnel", label: u, url: u });
    }
    if (tailscaleEnabled && tailscaleUrl) {
      const u = wrap(tailscaleUrl);
      opts.push({ value: "tailscale", label: u, url: u });
    }
    if (cloudEnabled && cloudUrl) {
      const u = wrap(cloudUrl);
      opts.push({ value: "cloud", label: u, url: u });
    }
    savedPresets.forEach((preset) => {
      opts.push({ value: `saved:${preset.name}`, label: preset.baseUrl, url: preset.baseUrl, saved: true, name: preset.name });
    });
    return opts;
  };

  let {
    value,
    onChange,
    requiresExternalUrl = false,
    tunnelEnabled = false,
    tunnelPublicUrl = "",
    tailscaleEnabled = false,
    tailscaleUrl = "",
    cloudEnabled = false,
    cloudUrl = "",
    withV1 = true,
    currentUrl = "",
  } = $props();

  let savedPresets = $state([]);
  let pickerOpen = $state(false);
  let draftUrl = $state("");
  let appliedCurrentUrl = "";

  onMount(() => {
    const sync = () => {
      savedPresets = readPresets();
    };
    sync();
    return subscribePresets(sync);
  });

  $effect(() => {
    if (pickerOpen) draftUrl = "";
  });

  const options = $derived(
    buildOptions({
      requiresExternalUrl,
      tunnelEnabled,
      tunnelPublicUrl,
      tailscaleEnabled,
      tailscaleUrl,
      cloudEnabled,
      cloudUrl,
      savedPresets,
      withV1,
    })
  );

  // Adopt the configured URL only when it changes; never overwrite a manual choice.
  $effect(() => {
    const cur = currentUrl;
    const opts = options;
    const change = onChange;
    const val = value;
    const v1 = withV1;
    if (!cur) return;
    const desired = normalizeUrl(cur, v1);
    if (!desired || appliedCurrentUrl === desired) return;
    appliedCurrentUrl = desired;
    if (normalizeUrl(val, v1) === desired) return;
    const match = opts.find((option) => normalizeUrl(option.url, v1) === desired);
    untrack(() => change(match ? match.url : desired));
  });

  // First visit: start from the first available endpoint.
  $effect(() => {
    const val = value;
    const cur = currentUrl;
    const opts = options;
    const change = onChange;
    if (val || cur || !opts.length) return;
    untrack(() => change(opts[0].url));
  });

  const selected = $derived(
    options.find((option) => normalizeUrl(option.url, withV1) === normalizeUrl(value, withV1))
  );
  const displayValue = $derived(selected?.label || value || "Select endpoint");

  const choose = (url) => {
    onChange(url);
    pickerOpen = false;
  };

  const useCustom = () => {
    const url = normalizeUrl(draftUrl.trim(), withV1);
    if (url) choose(url);
  };

  const removeSaved = (name, url) => {
    deletePreset(name);
    if (normalizeUrl(value, withV1) === normalizeUrl(url, withV1)) onChange("");
  };
</script>

<div class="min-w-0">
  <button
    type="button"
    onclick={() => (pickerOpen = true)}
    aria-haspopup="dialog"
    aria-expanded={pickerOpen}
    aria-label={`Endpoint: ${displayValue}`}
    class="flex h-9 w-full min-w-0 items-center justify-between gap-2 rounded-full px-3 text-left text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
  >
    <span class={`min-w-0 truncate font-mono ${value ? "" : "text-text-muted"}`}>{displayValue}</span>
    <span class="material-symbols-outlined shrink-0 text-text-muted" style="font-size: 14px;">expand_more</span>
  </button>

  <Modal isOpen={pickerOpen} onClose={() => (pickerOpen = false)} title="Select Endpoint" size="md">
    <div class="flex flex-col gap-1.5">
      {#each options as option (option.value)}
        <div class="flex items-center gap-1">
          <button
            type="button"
            onclick={() => choose(option.url)}
            aria-pressed={selected?.value === option.value}
            class={`flex min-w-0 flex-1 items-center justify-between gap-2 rounded-xl px-3 py-2 text-left text-xs transition-colors ${
              selected?.value === option.value ? "bg-primary/10 text-primary" : "text-text-main hover:bg-surface-2"
            }`}
          >
            <span class="min-w-0 truncate font-mono">{option.label}</span>
            {#if selected?.value === option.value}
              <span class="material-symbols-outlined text-[16px]">check</span>
            {/if}
          </button>
          {#if option.saved}
            <button
              type="button"
              onclick={() => removeSaved(option.name, option.url)}
              title="Delete saved endpoint"
              aria-label="Delete saved endpoint"
              class="flex size-8 shrink-0 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
            >
              <span class="material-symbols-outlined" style="font-size: 16px;">delete</span>
            </button>
          {/if}
        </div>
      {/each}

      {#if options.length === 0}
        <p class="px-1 py-1 text-xs text-text-muted">No endpoints available — enter one below.</p>
      {/if}

      <div class="mt-2 rounded-2xl border border-border bg-surface-2/50 p-3">
        <p class="text-xs font-medium text-text-main">Use a custom endpoint</p>
        <p id="custom-endpoint-help" class="mt-0.5 text-xs text-text-muted">
          {withV1 ? "Use a URL ending in /v1." : "Use the full base URL."}
        </p>
        <div class="mt-2 flex items-center gap-2">
          <input
            type="url"
            value={draftUrl}
            oninput={(event) => (draftUrl = event.currentTarget.value)}
            onkeydown={(event) => { if (event.key === "Enter") useCustom(); }}
            placeholder={withV1 ? "https://example.com/v1" : "https://example.com"}
            aria-label="Custom endpoint"
            aria-describedby="custom-endpoint-help"
            autocomplete="off"
            spellcheck={false}
            class="h-9 min-w-0 flex-1 rounded-full px-3 font-mono text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
          />
          <Button size="sm" onclick={useCustom} disabled={!draftUrl.trim()}>
            Use
          </Button>
        </div>
      </div>
    </div>
  </Modal>
</div>
