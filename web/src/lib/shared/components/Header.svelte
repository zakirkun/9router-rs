<script>
  import { onMount } from "svelte";
  import { page } from "$app/state";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import HeaderMenu from "$lib/shared/components/HeaderMenu.svelte";
  import HeaderLanguage from "$lib/shared/components/HeaderLanguage.svelte";
  import ThemeToggle from "$lib/shared/components/ThemeToggle.svelte";
  import DonateModal from "$lib/shared/components/DonateModal.svelte";
  import { useHeaderSearchStore } from "$lib/store/headerSearchStore";
  import { useHeaderFilterStore } from "$lib/store/headerFilterStore";
  import { MEDIA_PROVIDER_KINDS, AI_PROVIDERS, OAUTH_PROVIDERS, APIKEY_PROVIDERS } from "$lib/shared/constants/providers";
  import { getProviderIconSrc } from "$lib/shared/utils/providerIcon";
  import { translate } from "$lib/i18n/runtime";

  const getPageInfo = (pathname) => {
    if (!pathname) return { title: "", description: "", breadcrumbs: [] };

    const mediaDetailMatch = pathname.match(/\/media-providers\/([^/]+)\/([^/]+)$/);
    if (mediaDetailMatch) {
      const kindId = mediaDetailMatch[1];
      const providerId = mediaDetailMatch[2];
      const kindConfig = MEDIA_PROVIDER_KINDS.find((k) => k.id === kindId);
      const provider = AI_PROVIDERS[providerId];
      return {
        title: provider?.name || providerId,
        description: "",
        breadcrumbs: [
          { label: "Media Providers", href: `/dashboard/media-providers/${kindId}` },
          { label: kindConfig?.label || kindId, href: `/dashboard/media-providers/${kindId}` },
          { label: provider?.name || providerId, image: getProviderIconSrc(providerId) },
        ],
      };
    }

    const mediaKindMatch = pathname.match(/\/media-providers\/([^/]+)$/);
    if (mediaKindMatch) {
      const kindId = mediaKindMatch[1];
      const kindConfig = MEDIA_PROVIDER_KINDS.find((k) => k.id === kindId);
      return {
        title: kindConfig?.label || kindId,
        description: `Manage your ${kindConfig?.label || kindId} providers`,
        icon: kindConfig?.icon || "perm_media",
        breadcrumbs: [],
      };
    }

    const providerMatch = pathname.match(/\/providers\/([^/]+)$/);
    if (providerMatch) {
      const providerId = providerMatch[1];
      const providerInfo = OAUTH_PROVIDERS[providerId] || APIKEY_PROVIDERS[providerId];
      if (providerInfo) {
        return {
          title: providerInfo.name,
          description: "",
          breadcrumbs: [
            { label: "Providers", href: "/dashboard/providers" },
            {
              label: providerInfo.name,
              image: getProviderIconSrc(providerInfo.id),
            },
          ],
        };
      }
    }

    if (pathname.includes("/providers") && !pathname.includes("/media-providers"))
      return { title: "Providers", description: "Manage your AI provider connections", icon: "dns", breadcrumbs: [] };
    if (pathname.includes("/combos"))
      return { title: "Combos", description: "Model combos with fallback", icon: "layers", breadcrumbs: [] };
    if (pathname.includes("/usage"))
      return { title: "Usage & Analytics", description: "Monitor your API usage, token consumption, and request logs", icon: "bar_chart", breadcrumbs: [] };
    if (pathname.includes("/auth-files"))
      return { title: "Auth Files", description: "Map provider credentials stored in the local database", icon: "vpn_key", breadcrumbs: [] };
    if (pathname.includes("/quota"))
      return { title: "Quota Tracker", description: "Track and manage your API quota limits", icon: "data_usage", breadcrumbs: [] };
    if (pathname.includes("/mitm"))
      return { title: "MITM Proxy", description: "Intercept CLI tool traffic and route through 9Router", icon: "security", breadcrumbs: [] };
    if (pathname.includes("/token-saver"))
      return { title: "Token Saver", description: "Compress prompts and outputs to save tokens", icon: "savings", breadcrumbs: [] };
    if (pathname.includes("/cli-tools"))
      return { title: "CLI Tools", description: "Configure CLI tools", icon: "terminal", breadcrumbs: [] };
    if (pathname.includes("/proxy-pools"))
      return { title: "Proxy Pools", description: "Manage your proxy pool configurations", icon: "lan", breadcrumbs: [] };
    if (pathname.includes("/skills"))
      return { title: "Agent Skills", description: "Copy a link and paste to your AI to use 9Router — no install needed", icon: "extension", breadcrumbs: [] };
    if (pathname.includes("/endpoint"))
      return { title: "Endpoint", description: "API endpoint configuration", icon: "api", breadcrumbs: [] };
    if (pathname.includes("/settings/pricing"))
      return { title: "Pricing", description: "Configure pricing rates for cost tracking", icon: "payments", breadcrumbs: [] };
    if (pathname.includes("/profile"))
      return { title: "Settings", description: "Manage your preferences", icon: "settings", breadcrumbs: [] };
    if (pathname.includes("/translator"))
      return { title: "Translator", description: "Debug translation flow between formats", icon: "translate", breadcrumbs: [] };
    if (pathname.includes("/console-log"))
      return { title: "Console Log", description: "Live server console output", icon: "monitor", breadcrumbs: [] };
    if (pathname === "/dashboard")
      return { title: "Endpoint", description: "API endpoint configuration", icon: "api", breadcrumbs: [] };
    return { title: "", description: "", breadcrumbs: [] };
  };

  let { onMenuClick = undefined, showMenuButton = true } = $props();

  let displayName = $state("");
  let loginMethod = $state("");
  let donateOpen = $state(false);

  const pageInfo = $derived(getPageInfo(page.url.pathname));

  onMount(() => {
    let cancelled = false;
    async function loadAuthStatus() {
      try {
        const res = await fetch("/api/auth/status", { cache: "no-store" });
        if (!res.ok) return;
        const data = await res.json();
        if (!cancelled) {
          displayName =
            data?.displayName ||
            data?.samlName ||
            data?.samlEmail ||
            data?.oidcName ||
            data?.oidcEmail ||
            "";
          loginMethod = data?.loginMethod || "";
        }
      } catch {
        if (!cancelled) {
          displayName = "";
          loginMethod = "";
        }
      }
    }
    loadAuthStatus();
    return () => {
      cancelled = true;
    };
  });

  async function handleLogout() {
    try {
      const res = await fetch("/api/auth/logout", { method: "POST" });
      if (res.ok) {
        window.location.assign("/login");
      }
    } catch (err) {
      console.error("Failed to logout:", err);
    }
  }
</script>

<header class="shrink-0 flex items-center justify-between gap-3 px-4 lg:px-6 py-2 z-20">
  <!-- Mobile menu button -->
  <div class="flex items-center gap-3 lg:hidden shrink-0">
    {#if showMenuButton}
      <button
        type="button"
        onclick={onMenuClick}
        class="p-2 -ml-2 rounded-full text-text-main hover:text-primary hover:bg-white/45 dark:hover:bg-white/8 transition-colors"
        aria-label="Open navigation"
      >
        <span class="material-symbols-outlined">menu</span>
      </button>
    {/if}
  </div>

  <!-- Page title with breadcrumbs -->
  <div class="flex flex-col min-w-0 flex-1">
    {#if pageInfo.breadcrumbs.length > 0}
      <div class="flex items-center gap-1.5 sm:gap-2 min-w-0">
        {#each pageInfo.breadcrumbs as crumb, index (`${crumb.label}-${crumb.href || "current"}`)}
          <div
            class={`items-center gap-1.5 sm:gap-2 min-w-0 ${
              index < pageInfo.breadcrumbs.length - 1 ? "hidden sm:flex shrink-0" : "flex flex-1"
            }`}
          >
            {#if index > 0}
              <span class="material-symbols-outlined text-text-muted text-base hidden sm:inline">
                chevron_right
              </span>
            {/if}
            {#if crumb.href}
              <a
                href={crumb.href}
                class="text-text-muted hover:text-primary transition-colors truncate"
              >
                {crumb.label}
              </a>
            {:else}
              <div class="flex items-center gap-1.5 sm:gap-2 min-w-0">
                {#if crumb.image}
                  <ProviderIcon
                    src={crumb.image}
                    alt={crumb.label}
                    size={28}
                    className="object-contain rounded max-w-[24px] max-h-[24px] sm:max-w-[28px] sm:max-h-[28px] shrink-0"
                    fallbackText={crumb.label.slice(0, 2).toUpperCase()}
                  />
                {/if}
                <h1 class="text-base lg:text-2xl font-semibold text-text-main tracking-tight truncate">
                  {translate(crumb.label)}
                </h1>
              </div>
            {/if}
          </div>
        {/each}
      </div>
    {:else if pageInfo.title}
      <div>
        <div class="flex items-center gap-2">
          {#if pageInfo.icon}
            <span class="material-symbols-outlined text-primary text-xl lg:text-2xl">
              {pageInfo.icon}
            </span>
          {/if}
          <h1 class="text-base lg:text-2xl font-semibold tracking-tight truncate">
            {translate(pageInfo.title)}
          </h1>
        </div>
        {#if pageInfo.description}
          <p class="hidden lg:block text-sm text-text-muted truncate">
            {translate(pageInfo.description)}
          </p>
        {/if}
      </div>
    {/if}
  </div>

  <!-- Right actions -->
  <div class="flex items-center gap-1.5 shrink-0">
    {#if displayName && (loginMethod === "OIDC" || loginMethod === "SAML")}
      <div
        class="hidden sm:flex h-9 items-center max-w-[220px] px-3 rounded-full lg-inset text-xs text-text-muted truncate"
        title={displayName}
      >
        <span aria-hidden="true" class="material-symbols-outlined mr-1.5 text-primary" style="font-size: 14px">person</span>
        <span class="truncate">{displayName}</span>
        <span class="ml-2 shrink-0 rounded-full bg-primary/10 px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-primary">
          {loginMethod}
        </span>
      </div>
    {/if}

    <!-- HeaderFilter -->
    {#if $useHeaderFilterStore.visible}
      <div class="relative w-[120px] sm:w-[140px]">
        <select
          value={$useHeaderFilterStore.value}
          onchange={(e) => useHeaderFilterStore.getState().setValue(e.target.value)}
          aria-label="Filter"
          class="w-full h-9 pl-3 rounded-full lg-inset appearance-none text-sm text-text-main cursor-pointer focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 transition-all"
        >
          {#each $useHeaderFilterStore.options as option (option.value)}
            <option value={option.value}>{option.label}</option>
          {/each}
        </select>
      </div>
    {/if}

    <!-- HeaderSearch -->
    {#if $useHeaderSearchStore.visible}
      <div class="relative w-[160px] sm:w-[220px]">
        <span class="material-symbols-outlined absolute left-2.5 top-1/2 -translate-y-1/2 text-text-muted pointer-events-none" style="font-size: 18px">
          search
        </span>
        <input
          type="text"
          value={$useHeaderSearchStore.query}
          oninput={(e) => useHeaderSearchStore.getState().setQuery(e.target.value)}
          placeholder={$useHeaderSearchStore.placeholder}
          aria-label={$useHeaderSearchStore.placeholder || "Search"}
          class="w-full h-9 pl-8 pr-8 rounded-full lg-inset text-sm text-text-main placeholder:text-text-muted/70 focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 transition-all"
        />
        {#if $useHeaderSearchStore.query}
          <button
            type="button"
            onclick={() => useHeaderSearchStore.getState().setQuery("")}
            class="absolute right-1 top-1/2 -translate-y-1/2 text-text-muted hover:text-text-main p-0.5 rounded"
            aria-label="Clear search"
          >
            <span class="material-symbols-outlined" style="font-size: 16px">close</span>
          </button>
        {/if}
      </div>
    {/if}

    <button
      type="button"
      onclick={() => (donateOpen = true)}
      class="hidden sm:flex h-9 items-center gap-1.5 px-3.5 rounded-full lg-inset text-sm font-medium text-text-muted transition-colors hover:text-text-main"
      aria-label="Donate"
    >
      <span aria-hidden="true" class="material-symbols-outlined text-brand-500" style="font-size: 18px">volunteer_activism</span>
      <span class="hidden sm:inline">Donate</span>
    </button>
    <div class="flex h-9 items-center gap-0.5 rounded-full lg-inset p-0.5">
      <ThemeToggle />
      <HeaderLanguage />
      <HeaderMenu onLogout={handleLogout} />
    </div>
  </div>
  <DonateModal isOpen={donateOpen} onClose={() => (donateOpen = false)} />
</header>
