<script>
  import { onMount } from "svelte";
  import { page } from "$app/state";
  import { cn } from "$lib/shared/utils/cn";
  import { portal } from "$lib/shared/utils/portal";
  import { APP_CONFIG, UPDATER_CONFIG } from "$lib/shared/constants/config";
  import { MEDIA_PROVIDER_KINDS } from "$lib/shared/constants/providers";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import useSettingsStore from "$lib/store/settingsStore";
  import Button from "./Button.svelte";
  import ConfirmModal from "./ConfirmModal.svelte";

  const VISIBLE_MEDIA_KINDS = ["embedding", "image", "video", "tts", "stt", "systemone"];
  const COMBINED_WEB_ITEM = {
    id: "web",
    label: "Web Fetch & Search",
    icon: "travel_explore",
    href: "/dashboard/media-providers/web",
  };

  const navItems = [
    { href: "/dashboard/endpoint", label: "Endpoint & Key", icon: "api" },
    { href: "/dashboard/organizations", label: "Organizations", icon: "groups" },
    { href: "/dashboard/providers", label: "Providers", icon: "dns" },
    { href: "/dashboard/combos", label: "Combo & Vision Adapter", icon: "layers" },
    { href: "/dashboard/usage", label: "Usage", icon: "bar_chart" },
    { href: "/dashboard/quota", label: "Quota Tracker", icon: "data_usage" },
    { href: "/dashboard/token-saver", label: "Token Saver", icon: "savings" },
    { href: "/dashboard/cli-tools", label: "CLI Tools", icon: "terminal" },
  ];

  const debugItems = [
    { href: "/dashboard/console-log", label: "Console Log", icon: "terminal" },
    { href: "/dashboard/translator", label: "Translator", icon: "translate" },
  ];

  const systemItems = [
    { href: "/dashboard/proxy-pools", label: "Proxy Pools", icon: "lan" },
    { href: "/dashboard/skills", label: "Skills", icon: "extension" },
    { href: "/status", label: "Public Status", icon: "monitoring" },
  ];

  let { onClose = undefined } = $props();

  const pathname = $derived(page.url.pathname);
  let mediaOpen = $state(false);
  let isDisconnected = $state(false);
  let updateInfo = $state(null);
  let showUpdateModal = $state(false);
  let isUpdating = $state(false);
  let shutdownCountdown = $state(0);
  let enableTranslator = $state(false);
  const clip = useCopyToClipboard(2000);

  const INSTALL_CMD = UPDATER_CONFIG.installCmdLatest;

  onMount(() => {
    useSettingsStore
      .getState()
      .fetchSettings()
      .then((data) => {
        if (data?.enableTranslator) enableTranslator = true;
      });

    const timer = setTimeout(() => {
      fetch("/api/version")
        .then((res) => res.json())
        .then((data) => {
          if (data.hasUpdate) updateInfo = data;
        })
        .catch(() => {});
    }, 2500);
    return () => clearTimeout(timer);
  });

  function isActive(href) {
    if (href === "/dashboard/endpoint") {
      return pathname === "/dashboard" || pathname.startsWith("/dashboard/endpoint");
    }
    return pathname.startsWith(href);
  }

  function handleUpdate() {
    showUpdateModal = false;
    isUpdating = true;
  }

  async function handleCopyAndShutdown() {
    try {
      await navigator.clipboard.writeText(INSTALL_CMD);
    } catch {
      /* clipboard blocked */
    }
    clip.copy(INSTALL_CMD);
    let remaining = UPDATER_CONFIG.shutdownCountdownSec;
    shutdownCountdown = remaining;
    const timer = setInterval(() => {
      remaining -= 1;
      shutdownCountdown = remaining;
      if (remaining <= 0) {
        clearInterval(timer);
        fetch("/api/version/shutdown", { method: "POST" }).catch(() => {});
        isDisconnected = true;
      }
    }, 1000);
  }

  function handleCancelUpdate() {
    isUpdating = false;
    shutdownCountdown = 0;
  }

  const isCountingDown = $derived(shutdownCountdown > 0);
</script>

<aside aria-label="Sidebar" class="flex w-72 flex-col lg-glass-strong lg-pane rounded-[28px] overflow-hidden transition-colors duration-300 h-full">
  <!-- Traffic lights -->
  <div class="flex items-center gap-2 px-5 pt-4 pb-1.5">
    <div class="w-3 h-3 rounded-full bg-[#FF5F56]"></div>
    <div class="w-3 h-3 rounded-full bg-[#FFBD2E]"></div>
    <div class="w-3 h-3 rounded-full bg-[#27C93F]"></div>
  </div>

  <!-- Logo -->
  <div class="px-5 py-3 flex flex-col gap-2">
    <a href="/dashboard" class="flex items-center gap-3">
      <div class="flex items-center justify-center size-9 rounded-[12px] bg-gradient-to-br from-brand-500 to-brand-700 ring-1 ring-black/5 dark:ring-white/10">
        <span class="material-symbols-outlined text-white text-[20px]">hub</span>
      </div>
      <div class="flex flex-col">
        <h1 class="text-lg font-semibold tracking-tight text-text-main">
          {APP_CONFIG.name}
        </h1>
        <span class="text-xs text-text-muted">v{APP_CONFIG.version}</span>
      </div>
    </a>
    {#if updateInfo}
      <div class="flex flex-col gap-1.5 rounded p-1 -m-1">
        <span class="text-xs font-semibold text-green-700 dark:text-amber-500">
          ↑ New version available: v{updateInfo.latestVersion}
        </span>
        <div class="flex items-center gap-2">
          <button
            onclick={() => (showUpdateModal = true)}
            class="px-2 py-1 rounded bg-green-700 hover:bg-green-800 dark:bg-amber-500 dark:hover:bg-amber-600 dark:text-[#1a1a1a] text-[11px] font-semibold transition-colors cursor-pointer"
          >
            Update now
          </button>
          <button
            onclick={() => clip.copy(INSTALL_CMD)}
            title="Copy install command"
            class="flex-1 text-left hover:opacity-80 transition-opacity cursor-pointer min-w-0"
          >
            <code class="block text-[10px] text-green-700/80 dark:text-amber-400/70 font-mono truncate">
              {clip.copied ? "✓ copied!" : INSTALL_CMD}
            </code>
          </button>
        </div>
      </div>
    {/if}
  </div>

  <!-- Navigation -->
  <nav aria-label="Main navigation" class="flex-1 px-3 py-1 space-y-0.5 overflow-y-auto custom-scrollbar">
    {#each navItems as item (item.href)}
      <a
        href={item.href}
        aria-current={isActive(item.href) ? "page" : undefined}
        onclick={onClose}
        class={cn(
          "lg-nav-item flex items-center gap-2.5 px-3 py-1 rounded-full transition-all group",
          isActive(item.href)
            ? "lg-nav-active text-text-main"
            : "text-text-muted hover:text-text-main"
        )}
      >
        <span
          class={cn(
            "material-symbols-outlined text-[12px]",
            isActive(item.href) ? "fill-1" : "group-hover:text-primary transition-colors"
          )}
        >
          {item.icon}
        </span>
        <span class="text-[13px] font-medium">{item.label}</span>
      </a>
    {/each}

    <!-- System section -->
    <div class="pt-4 mt-2 space-y-0.5">
      <p class="px-3 text-[11px] font-semibold text-text-muted uppercase tracking-wider mb-1.5">
        System
      </p>

      <!-- Media Providers accordion -->
      <button
        type="button"
        aria-expanded={mediaOpen}
        aria-controls="media-providers-subnav"
        onclick={() => (mediaOpen = !mediaOpen)}
        class={cn(
          "w-full lg-nav-item flex items-center gap-2.5 px-3 py-1 rounded-full transition-all group",
          pathname.startsWith("/dashboard/media-providers")
            ? "lg-nav-active text-text-main"
            : "text-text-muted hover:text-text-main"
        )}
      >
        <span class="material-symbols-outlined text-[12px]">perm_media</span>
        <span class="text-[13px] font-medium flex-1 text-left">Media Providers</span>
        <span
          class="material-symbols-outlined text-[10px] transition-transform"
          style={`transform: ${mediaOpen ? "rotate(180deg)" : "rotate(0deg)"}`}
        >
          expand_more
        </span>
      </button>
      {#if mediaOpen}
        <div id="media-providers-subnav" class="pl-3">
          {#each MEDIA_PROVIDER_KINDS.filter((k) => VISIBLE_MEDIA_KINDS.includes(k.id)) as kind (kind.id)}
            <a
              href={`/dashboard/media-providers/${kind.id}`}
              onclick={onClose}
              class={cn(
                "lg-nav-item flex items-center gap-2 px-3.5 py-1 rounded-full transition-all group",
                pathname.startsWith(`/dashboard/media-providers/${kind.id}`)
                  ? "lg-nav-active text-text-main"
                  : "text-text-muted hover:text-text-main"
              )}
            >
              <span class="material-symbols-outlined text-[11px]">{kind.icon}</span>
              <span class="text-[13px]">{kind.label}</span>
            </a>
          {/each}
          <a
            href={COMBINED_WEB_ITEM.href}
            onclick={onClose}
            class={cn(
              "lg-nav-item flex items-center gap-2 px-3.5 py-1 rounded-full transition-all group",
              pathname.startsWith(COMBINED_WEB_ITEM.href)
                ? "lg-nav-active text-text-main"
                : "text-text-muted hover:text-text-main"
            )}
          >
            <span class="material-symbols-outlined text-[11px]">{COMBINED_WEB_ITEM.icon}</span>
            <span class="text-[13px]">{COMBINED_WEB_ITEM.label}</span>
          </a>
        </div>
      {/if}

      {#each systemItems as item (item.href)}
        <a
          href={item.href}
          aria-current={isActive(item.href) ? "page" : undefined}
          onclick={onClose}
          class={cn(
            "lg-nav-item flex items-center gap-2.5 px-3 py-1 rounded-full transition-all group",
            isActive(item.href)
              ? "lg-nav-active text-text-main"
              : "text-text-muted hover:text-text-main"
          )}
        >
          <span
            class={cn(
              "material-symbols-outlined text-[12px]",
              isActive(item.href) ? "fill-1" : "group-hover:text-primary transition-colors"
            )}
          >
            {item.icon}
          </span>
          <span class="text-[13px] font-medium">{item.label}</span>
        </a>
      {/each}

      <!-- Debug items (inside System section, before Settings) -->
      {#each debugItems as item (item.href)}
        {#if item.href !== "/dashboard/translator" || enableTranslator}
          <a
            href={item.href}
            aria-current={isActive(item.href) ? "page" : undefined}
            onclick={onClose}
            class={cn(
              "lg-nav-item flex items-center gap-2.5 px-3 py-1 rounded-full transition-all group",
              isActive(item.href)
                ? "lg-nav-active text-text-main"
                : "text-text-muted hover:text-text-main"
            )}
          >
            <span
              class={cn(
                "material-symbols-outlined text-[12px]",
                isActive(item.href) ? "fill-1" : "group-hover:text-primary transition-colors"
              )}
            >
              {item.icon}
            </span>
            <span class="text-[13px] font-medium">{item.label}</span>
          </a>
        {/if}
      {/each}

      <!-- Remote -->
      <a
        href="https://9remote.cc"
        target="_blank"
        rel="noreferrer"
        onclick={onClose}
        class={cn(
          "lg-nav-item flex items-center gap-3 px-3 py-1.5 rounded-full transition-all group w-full",
          "text-text-muted hover:text-text-main"
        )}
      >
        <span class="material-symbols-outlined text-[12px] group-hover:text-primary transition-colors">
          computer
        </span>
        <span class="text-[13px] font-medium">9Remote</span>
        <span class="ml-auto text-[10px] font-semibold px-1.5 py-0.5 rounded-[3px] bg-orange-500/15 text-orange-700 dark:text-orange-300">
          HOT
        </span>
      </a>

      <!-- 9English -->
      <a
        href="https://9english.net/"
        target="_blank"
        rel="noreferrer"
        onclick={onClose}
        class={cn(
          "lg-nav-item flex items-center gap-3 px-3 py-1.5 rounded-full transition-all group w-full",
          "text-text-muted hover:text-text-main"
        )}
      >
        <span class="material-symbols-outlined text-[12px] group-hover:text-primary transition-colors">
          translate
        </span>
        <span class="text-[13px] font-medium">9English</span>
      </a>

      <!-- Settings -->
      <a
        href="/dashboard/profile"
        aria-current={isActive("/dashboard/profile") ? "page" : undefined}
        onclick={onClose}
        class={cn(
          "lg-nav-item flex items-center gap-2.5 px-3 py-1 rounded-full transition-all group",
          isActive("/dashboard/profile")
            ? "lg-nav-active text-text-main"
            : "text-text-muted hover:text-text-main"
        )}
      >
        <span
          class={cn(
            "material-symbols-outlined text-[12px]",
            isActive("/dashboard/profile") ? "fill-1" : "group-hover:text-primary transition-colors"
          )}
        >
          settings
        </span>
        <span class="text-[13px] font-medium">Settings</span>
      </a>
    </div>
  </nav>
</aside>

<!-- Update Confirmation Modal -->
<ConfirmModal
  isOpen={showUpdateModal}
  onClose={() => (showUpdateModal = false)}
  onConfirm={handleUpdate}
  title="Update 9Router"
  message={`Show install command for v${updateInfo?.latestVersion || ""}? You can copy it and shutdown to install manually.`}
  confirmText="Show Command"
  cancelText="Cancel"
  variant="primary"
/>

<!-- Disconnected / Updating Overlay -->
{#if isDisconnected || isUpdating}
  <div
    use:portal
    role="alertdialog"
    aria-modal="true"
    aria-label="Server status"
    class="fixed inset-0 z-[100] flex items-center justify-center lg-scrim p-6"
  >
    {#if isUpdating}
      <div class="w-full max-w-lg rounded-[28px] lg-glass-strong border border-border p-6 text-text-main">
        <div class="flex items-center gap-3 mb-4">
          <div class="flex items-center justify-center size-11 rounded-full bg-amber-500/15 text-amber-700 dark:text-amber-400">
            <span aria-hidden="true" class="material-symbols-outlined text-[24px]">content_copy</span>
          </div>
          <div>
            <h2 class="text-lg font-semibold">
              Update 9Router{updateInfo?.latestVersion ? ` to v${updateInfo.latestVersion}` : ""}
            </h2>
            <p class="text-xs text-text-muted">
              {isDisconnected
                ? "Server stopped. Paste the command into a terminal to install."
                : isCountingDown
                  ? `Command copied. Server will stop in ${shutdownCountdown}s...`
                  : "Click the button below to copy the install command and shutdown."}
            </p>
          </div>
        </div>

        <p class="text-sm text-text-main mb-2">Install command:</p>
        <div class="w-full px-3 py-2 rounded-[12px] lg-inset mb-4">
          <code class="text-xs font-mono text-amber-700 dark:text-amber-400 break-all">{INSTALL_CMD}</code>
        </div>

        <ol class="text-xs text-text-muted space-y-1 list-decimal list-inside mb-4">
          <li>Click <strong>Copy &amp; Shutdown</strong> below.</li>
          <li>Paste the command into your terminal and press Enter.</li>
          <li>Run <code class="px-1 rounded bg-surface-2 text-green-700 dark:text-green-400">9router.rs</code> again after install.</li>
        </ol>

        {#if isDisconnected}
          <Button variant="secondary" fullWidth onClick={() => globalThis.location.reload()}>
            Reload Page
          </Button>
        {:else}
          <div class="flex gap-2">
            <Button variant="secondary" onClick={handleCancelUpdate} disabled={isCountingDown}>
              Cancel
            </Button>
            <Button variant="primary" fullWidth onClick={handleCopyAndShutdown} disabled={isCountingDown}>
              {clip.copied
                ? "✓ Copied — shutting down..."
                : isCountingDown
                  ? `Shutting down in ${shutdownCountdown}s`
                  : "Copy & Shutdown"}
            </Button>
          </div>
        {/if}
      </div>
    {:else}
      <div class="text-center p-8">
        <div class="flex items-center justify-center size-16 rounded-full bg-red-500/20 text-red-500 mx-auto mb-4">
          <span aria-hidden="true" class="material-symbols-outlined text-[32px]">power_off</span>
        </div>
        <h2 class="text-xl font-semibold text-text-main mb-2">Server Disconnected</h2>
        <p class="text-text-muted mb-6">The proxy server has been stopped.</p>
        <Button variant="secondary" onClick={() => globalThis.location.reload()}>
          Reload Page
        </Button>
      </div>
    {/if}
  </div>
{/if}
