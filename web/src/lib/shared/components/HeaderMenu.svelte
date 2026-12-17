<script>
  import ChangelogModal from "./ChangelogModal.svelte";
  import ConfirmModal from "./ConfirmModal.svelte";

  let { onLogout = undefined } = $props();

  let isOpen = $state(false);
  let changelogOpen = $state(false);
  let shutdownOpen = $state(false);
  let isShuttingDown = $state(false);
  let menuEl = $state(null);
  let menuPanelEl = $state(null);
  let triggerEl = $state(null);

  async function handleShutdown() {
    isShuttingDown = true;
    try {
      await fetch("/api/version/shutdown", { method: "POST" });
    } catch {
      // Expected to fail as server shuts down; ignore error
    }
    isShuttingDown = false;
    shutdownOpen = false;
  }

  $effect(() => {
    if (!isOpen) return;
    const handleClickOutside = (e) => {
      if (menuEl && !menuEl.contains(e.target)) {
        isOpen = false;
      }
    };
    document.addEventListener("mousedown", handleClickOutside);
    const frame = requestAnimationFrame(() => {
      menuPanelEl?.querySelector('[role="menuitem"]')?.focus();
    });
    const handleEscape = (event) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      isOpen = false;
      triggerEl?.focus();
    };
    document.addEventListener("keydown", handleEscape);
    return () => {
      cancelAnimationFrame(frame);
      document.removeEventListener("mousedown", handleClickOutside);
      document.removeEventListener("keydown", handleEscape);
    };
  });

  const close = () => {
    isOpen = false;
  };

  function handleMenuKeyDown(event) {
    const items = Array.from(menuPanelEl?.querySelectorAll('[role="menuitem"]') || []);
    const index = items.indexOf(document.activeElement);
    if (event.key === "ArrowDown") {
      event.preventDefault();
      items[(index + 1) % items.length]?.focus();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      items[(index - 1 + items.length) % items.length]?.focus();
    } else if (event.key === "Home") {
      event.preventDefault();
      items[0]?.focus();
    } else if (event.key === "End") {
      event.preventDefault();
      items[items.length - 1]?.focus();
    } else if (event.key === "Tab") {
      isOpen = false;
    }
  }
</script>

<div class="relative" bind:this={menuEl}>
  <button
    bind:this={triggerEl}
    type="button"
    onclick={() => (isOpen = !isOpen)}
    class="flex size-8 items-center justify-center rounded-full text-text-muted hover:text-text-main hover:bg-white/45 dark:hover:bg-white/8 transition-all"
    title="Menu"
    aria-label={isOpen ? "Close menu" : "Open menu"}
    aria-haspopup="menu"
    aria-expanded={isOpen}
    aria-controls="app-menu"
  >
    <span aria-hidden="true" class="material-symbols-outlined" style="font-size: 18px">grid_view</span>
  </button>

  {#if isOpen}
    <div
      bind:this={menuPanelEl}
      id="app-menu"
      class="absolute right-0 top-full mt-2 w-60 lg-menu rounded-[16px] z-50 lg-materialize origin-top-right overflow-hidden p-1.5"
      role="menu"
      aria-label="App menu"
      tabindex="-1"
      onkeydown={handleMenuKeyDown}
    >
      <button
        type="button"
        role="menuitem"
        onclick={() => {
          close();
          changelogOpen = true;
        }}
        class="flex items-center gap-3 w-full px-3.5 py-1.5 text-[13px] rounded-[10px] transition-colors text-text-main hover:bg-white/50 dark:hover:bg-white/8"
      >
        <span aria-hidden="true" class="material-symbols-outlined text-[18px] text-text-muted">history</span>
        <span class="flex-1 text-left">Change Log</span>
      </button>
      <div role="separator" class="my-1 h-px bg-border-subtle"></div>
      <button
        type="button"
        role="menuitem"
        onclick={() => {
          close();
          shutdownOpen = true;
        }}
        class="flex items-center gap-3 w-full px-3.5 py-1.5 text-[13px] rounded-[10px] transition-colors text-red-700 dark:text-red-400 hover:bg-red-500/10"
      >
        <span aria-hidden="true" class="material-symbols-outlined text-[18px]">power_settings_new</span>
        <span class="flex-1 text-left">Shutdown</span>
      </button>
      <button
        type="button"
        role="menuitem"
        onclick={() => {
          close();
          onLogout?.();
        }}
        class="flex items-center gap-3 w-full px-3.5 py-1.5 text-[13px] rounded-[10px] transition-colors text-red-700 dark:text-red-400 hover:bg-red-500/10"
      >
        <span aria-hidden="true" class="material-symbols-outlined text-[18px]">logout</span>
        <span class="flex-1 text-left">Logout</span>
      </button>
    </div>
  {/if}
</div>

<ChangelogModal isOpen={changelogOpen} onClose={() => (changelogOpen = false)} />
<ConfirmModal
  isOpen={shutdownOpen}
  onClose={() => (shutdownOpen = false)}
  onConfirm={handleShutdown}
  title="Close Proxy"
  message="Are you sure you want to close the proxy server?"
  confirmText="Close"
  cancelText="Cancel"
  variant="danger"
  loading={isShuttingDown}
/>
