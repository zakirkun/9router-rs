<script>
  import { portal } from "$lib/shared/utils/portal";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";
  import { GITHUB_CONFIG } from "$lib/shared/constants/config";

  let { isOpen = false, onClose = undefined } = $props();

  let data = $state(null);
  let loading = $state(false);
  let error = $state("");
  let modalEl = $state(null);

  useDialogBehavior(() => ({ isOpen, onClose, panel: modalEl }));

  $effect(() => {
    if (!isOpen || data) return;
    loading = true;
    error = "";
    fetch(GITHUB_CONFIG.donateUrl, { cache: "no-store" })
      .then((res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.json();
      })
      .then((json) => {
        data = json;
      })
      .catch((err) => {
        error = err.message || "Failed to load";
      })
      .finally(() => {
        loading = false;
      });
  });

  $effect(() => {
    if (!isOpen) return;
    const handleClickOutside = (e) => {
      if (modalEl && !modalEl.contains(e.target)) onClose?.();
    };
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  });
</script>

{#if isOpen}
  <div use:portal class="fixed inset-0 z-50 flex items-center justify-center p-4">
    <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
    <div class="absolute inset-0 lg-scrim" onclick={onClose}></div>
    <div
      bind:this={modalEl}
      role="dialog"
      aria-modal="true"
      aria-label="Support 9Router"
      tabindex="-1"
      class="relative w-full lg-glass-strong rounded-[28px] lg-materialize max-w-3xl flex flex-col max-h-[85vh]"
    >
      <div class="flex items-center justify-between p-3 border-b border-border">
        <h2 class="text-lg font-semibold text-text-main flex items-center gap-2">
          <span class="material-symbols-outlined text-pink-500">volunteer_activism</span>
          {data?.title || "Support 9Router"}
        </h2>
        <button
          type="button"
          onclick={onClose}
          class="p-2.5 rounded-full text-text-muted hover:bg-white/45 dark:hover:bg-white/8 transition-colors"
          aria-label="Close"
        >
          <span class="material-symbols-outlined text-[20px]">close</span>
        </button>
      </div>

      <div class="p-6 overflow-y-auto flex-1">
        {#if loading}
          <div class="flex items-center justify-center py-10 text-text-muted">
            <span class="material-symbols-outlined animate-spin mr-2">progress_activity</span>
            Loading...
          </div>
        {/if}
        {#if error}
          <div class="text-red-500 py-4">Failed to load donate info: {error}</div>
        {/if}
        {#if !loading && !error && data}
          {#if data.message}
            <p class="text-text-muted text-sm mb-6 text-center">{data.message}</p>
          {/if}
          <div class="grid grid-cols-1 sm:grid-cols-3 gap-4">
            {#each data.channels || [] as ch (ch.id)}
              <div class="flex flex-col items-center p-4 rounded-[18px] lg-inset hover:border-pink-500/40 transition-colors">
                <div
                  class="w-12 h-12 rounded-full flex items-center justify-center mb-3"
                  style={`background-color: ${ch.color}20; color: ${ch.color}`}
                >
                  <span class="material-symbols-outlined text-[26px]">{ch.icon}</span>
                </div>
                <div class="font-semibold text-text-main mb-1">{ch.label}</div>
                {#if ch.description}
                  <div class="text-xs text-text-muted mb-3 text-center">{ch.description}</div>
                {/if}
                {#if ch.qr}
                  <img
                    src={ch.qr}
                    alt={`${ch.label} QR`}
                    class="w-full max-w-[180px] aspect-square object-contain rounded-lg bg-white p-1"
                    loading="lazy"
                    decoding="async"
                  />
                {/if}
                {#if ch.url}
                  <a
                    href={ch.url}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="mt-3 inline-flex items-center gap-1 px-3 py-1.5 rounded-lg text-sm font-medium text-white hover:opacity-90 transition-opacity"
                    style={`background-color: ${ch.color}`}
                  >
                    Open
                    <span class="material-symbols-outlined text-[16px]">open_in_new</span>
                  </a>
                {/if}
              </div>
            {/each}
          </div>
        {/if}
      </div>
    </div>
  </div>
{/if}
