<script>
  import { portal } from "$lib/shared/utils/portal";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";
  import { GITHUB_CONFIG } from "$lib/shared/constants/config";

  let { isOpen = false, onClose = undefined } = $props();

  let html = $state("");
  let loading = $state(false);
  let error = $state("");
  let modalEl = $state(null);

  useDialogBehavior(() => ({ isOpen, onClose, panel: modalEl }));

  $effect(() => {
    if (!isOpen || html) return;
    loading = true;
    error = "";
    Promise.all([
      fetch(GITHUB_CONFIG.changelogUrl).then((res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.text();
      }),
      import("marked"),
    ])
      .then(([md, { marked }]) => {
        marked.setOptions({ gfm: true, breaks: true });
        html = marked.parse(md);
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
      if (modalEl && !modalEl.contains(e.target)) {
        onClose?.();
      }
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
      aria-label="Change Log"
      tabindex="-1"
      class="relative w-full lg-glass-strong rounded-[28px] lg-materialize max-w-3xl flex flex-col max-h-[85vh]"
    >
      <div class="flex items-center justify-between p-3 border-b border-border">
        <h2 class="text-lg font-semibold text-text-main">Change Log</h2>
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
          <div class="text-red-500 py-4">Failed to load changelog: {error}</div>
        {/if}
        {#if !loading && !error && html}
          <div class="changelog-body text-text-main">
            {@html html}
          </div>
        {/if}
      </div>
    </div>
  </div>
{/if}
