<script>
  import { portal } from "$lib/shared/utils/portal";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";

  const FEATURES = [
    { icon: "terminal", label: "Terminal", desc: "Full shell access" },
    { icon: "cast", label: "Desktop", desc: "Screen sharing" },
    { icon: "folder_open", label: "Files", desc: "Browse & edit files" },
  ];

  const BULLETS = [
    { icon: "qr_code_scanner", text: "Scan QR to connect instantly" },
    { icon: "wifi_off", text: "No port forwarding needed" },
    { icon: "devices", text: "Works on any device" },
  ];

  const NINE_REMOTE_URL = "https://9remote.cc";

  let { isOpen = false, onClose = undefined } = $props();

  let panelEl = $state(null);
  useDialogBehavior(() => ({ isOpen, onClose, panel: panelEl }));
</script>

{#if isOpen}
  <div use:portal class="fixed inset-0 z-[9999] flex items-center justify-center p-4">
    <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
    <div class="absolute inset-0 lg-scrim fade-in" onclick={onClose}></div>

    <div
      bind:this={panelEl}
      role="dialog"
      aria-modal="true"
      aria-label="9Remote"
      tabindex="-1"
      class="relative w-full max-w-sm rounded-[28px] overflow-hidden lg-glass-strong lg-materialize flex flex-col"
    >
      <!-- Header -->
      <div class="flex items-center justify-between px-5 py-3 border-b border-border-subtle">
        <div class="flex items-center gap-3">
          <div class="w-7 h-7 rounded-[8px] flex items-center justify-center bg-[#e56a4a]">
            <span class="material-symbols-outlined text-white text-base">terminal</span>
          </div>
          <span class="text-xs font-bold uppercase tracking-wider text-primary font-mono">9Remote</span>
        </div>
        <button
          type="button"
          onclick={onClose}
          aria-label="Close"
          class="p-2.5 rounded-[10px] text-text-muted hover:bg-surface-2 hover:text-text-main transition-colors"
        >
          <span class="material-symbols-outlined text-base">close</span>
        </button>
      </div>

      <!-- Body -->
      <div class="px-7 py-7 pb-9 flex flex-col gap-6">
        <div class="flex flex-col items-center gap-2 text-center mt-2">
          <div class="w-14 h-14 rounded-[14px] flex items-center justify-center mb-1 bg-[#e56a4a] shadow-[var(--shadow-warm)]">
            <span class="material-symbols-outlined text-white text-[30px]">terminal</span>
          </div>
          <h1 class="text-lg font-bold text-text-main tracking-tight">9Remote</h1>
          <p class="text-xs text-text-muted leading-5 max-w-[220px]">
            Access your terminal, desktop &amp; files from anywhere
          </p>
        </div>

        <div class="flex gap-2 w-full">
          {#each FEATURES as feat (feat.label)}
            <div class="flex-1 flex flex-col items-center gap-1.5 py-4 px-1 rounded-[10px] border border-border-subtle bg-surface-2">
              <span class="material-symbols-outlined text-primary text-[22px]">{feat.icon}</span>
              <p class="text-xs font-semibold text-text-main">{feat.label}</p>
              <p class="text-[10px] text-text-muted text-center leading-4">{feat.desc}</p>
            </div>
          {/each}
        </div>

        <div class="flex flex-col gap-3 w-full">
          {#each BULLETS as bullet (bullet.icon)}
            <div class="flex items-center gap-2.5">
              <span class="material-symbols-outlined flex-shrink-0 text-primary text-[16px]">{bullet.icon}</span>
              <span class="text-xs text-text-muted">{bullet.text}</span>
            </div>
          {/each}
        </div>

        <button
          type="button"
          onclick={() => window.open(NINE_REMOTE_URL, "_blank")}
          class="w-full py-3 flex items-center justify-center gap-2 text-sm font-semibold text-white rounded-[10px] bg-[#e56a4a] hover:bg-[#c24a2f] active:scale-[0.98] transition-all"
        >
          <span class="material-symbols-outlined text-base">open_in_new</span>
          Get 9Remote
        </button>
      </div>
    </div>
  </div>
{/if}
