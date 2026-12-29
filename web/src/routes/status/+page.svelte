<script>
  import { onMount, onDestroy } from "svelte";
  import Badge from "$lib/shared/components/Badge.svelte";
  import Button from "$lib/shared/components/Button.svelte";
  import Drawer from "$lib/shared/components/Drawer.svelte";
  import HeaderLanguage from "$lib/shared/components/HeaderLanguage.svelte";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import StatusCodeSnippets from "$lib/shared/components/StatusCodeSnippets.svelte";
  import ThemeToggle from "$lib/shared/components/ThemeToggle.svelte";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { cn } from "$lib/shared/utils/cn";
  import {
    buildCliEnvSnippet,
    fetchAuthStatus,
    fetchPublicStatus,
    formatCompactNumber,
    formatContext,
    formatNumber,
    formatRemaining,
    formatUptime,
    formatUsd,
    getGatewayStatusMeta,
    getLiveRemainingMs,
    getModelStatusMeta,
    pingModel,
  } from "$lib/shared/utils/publicStatus";

  const INITIAL_VISIBLE_ROWS = 40;
  const INITIAL_VISIBLE_PROVIDERS = 16;

  let status = $state(null);
  let auth = $state(null);
  let loading = $state(true);
  let refreshing = $state(false);
  let error = $state("");
  let lastUpdated = $state(null);
  let nowTick = $state(Date.now());
  let origin = $state("http://localhost:20128");

  // Interactive filters
  let search = $state("");
  let selectedProvider = $state("all");
  let statusFilter = $state("all");
  let capVision = $state(false);
  let capTools = $state(false);
  let capReasoning = $state(false);
  let capPdf = $state(false);
  let capAudio = $state(false);
  let showAllRows = $state(false);
  let showAllProviders = $state(false);
  let searchInputEl = $state(null);

  // Slide-over model inspector
  let inspected = $state(null);
  let pinging = $state(false);
  let pingResult = $state(null);

  const clip = useCopyToClipboard(1800);

  let pollTimer = null;
  let tickTimer = null;
  let activeController = null;

  const canEnterDashboard = $derived(
    auth ? auth.authenticated === true || auth.requireLogin === false : status ? status.requireLogin === false : false
  );

  const gatewayMeta = $derived(getGatewayStatusMeta(status?.gatewayStatus));

  const liveUptime = $derived.by(() => {
    if (!status) return "—";
    const elapsed = lastUpdated ? Math.max(0, Math.floor((nowTick - lastUpdated.getTime()) / 1000)) : 0;
    return formatUptime((status.uptimeSeconds ?? 0) + elapsed);
  });

  const lastUpdatedLabel = $derived.by(() => {
    if (!lastUpdated) return "";
    return lastUpdated.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
  });

  const modelStatusById = $derived.by(() => {
    const map = new Map();
    if (!status?.models) return map;
    for (const m of status.models) {
      map.set(m.id, m.status);
    }
    return map;
  });

  const selectedProviderMeta = $derived.by(() => {
    if (!status?.providers || selectedProvider === "all" || selectedProvider === "combo") return null;
    return status.providers.find((p) => p.id === selectedProvider) || null;
  });

  const visibleProviders = $derived.by(() => {
    const list = status?.providers || [];
    if (showAllProviders || list.length <= INITIAL_VISIBLE_PROVIDERS) return list;
    const head = list.slice(0, INITIAL_VISIBLE_PROVIDERS);
    if (
      selectedProvider !== "all" &&
      selectedProvider !== "combo" &&
      !head.some((p) => p.id === selectedProvider)
    ) {
      const picked = list.find((p) => p.id === selectedProvider);
      if (picked) return [...head, picked];
    }
    return head;
  });

  const filteredModels = $derived.by(() => {
    if (!status?.models) return [];
    const q = search.trim().toLowerCase();
    return status.models.filter((m) => {
      if (selectedProvider !== "all") {
        if (selectedProvider === "combo") {
          if (!m.isCombo) return false;
        } else if (m.provider !== selectedProvider) {
          return false;
        }
      }
      if (statusFilter === "combo") {
        if (!m.isCombo) return false;
      } else if (statusFilter !== "all" && m.status !== statusFilter) {
        return false;
      }
      if (capVision && !m.capabilities?.vision) return false;
      if (capTools && !m.capabilities?.tools) return false;
      if (capReasoning && !m.capabilities?.reasoning) return false;
      if (capPdf && !m.capabilities?.pdf) return false;
      if (capAudio && !m.capabilities?.audioInput) return false;
      if (q) {
        const matchId = m.id.toLowerCase().includes(q);
        const matchProv =
          (m.providerName || "").toLowerCase().includes(q) ||
          (m.provider || "").toLowerCase().includes(q);
        const matchMembers = Array.isArray(m.comboMembers)
          ? m.comboMembers.some((cm) => cm.toLowerCase().includes(q))
          : false;
        if (!matchId && !matchProv && !matchMembers) return false;
      }
      return true;
    });
  });

  const visibleModels = $derived(
    showAllRows ? filteredModels : filteredModels.slice(0, INITIAL_VISIBLE_ROWS)
  );

  const hasActiveFilters = $derived(
    search.trim() !== "" ||
      selectedProvider !== "all" ||
      statusFilter !== "all" ||
      capVision ||
      capTools ||
      capReasoning ||
      capPdf ||
      capAudio
  );

  const statusFilterOptions = $derived([
    { id: "all", label: "All", count: status?.summary?.totalModels ?? 0 },
    { id: "operational", label: "Operational", count: status?.summary?.operationalModels ?? 0 },
    { id: "cooldown", label: "Cooldown", count: status?.summary?.cooldownModels ?? 0 },
    { id: "degraded", label: "Degraded", count: status?.summary?.degradedModels ?? 0 },
    { id: "combo", label: "Combos", count: status?.summary?.totalCombos ?? 0 },
  ]);

  const cliEnvBlock = $derived(buildCliEnvSnippet(origin));

  async function load(silent = false) {
    if (activeController) activeController.abort();
    const controller = new AbortController();
    activeController = controller;

    if (silent) refreshing = true;
    else loading = true;
    error = "";

    try {
      const [st, authRes] = await Promise.all([
        fetchPublicStatus(controller.signal),
        fetchAuthStatus(controller.signal).catch(() => null),
      ]);
      if (controller.signal.aborted) return;
      status = st;
      if (authRes) auth = authRes;
      lastUpdated = new Date();
      if (inspected) {
        const refreshed = st.models?.find((m) => m.id === inspected.id);
        if (refreshed) inspected = refreshed;
      }
    } catch (err) {
      if (err?.name === "AbortError") return;
      error = err instanceof Error ? err.message : "Unable to reach 9Router gateway";
    } finally {
      if (activeController === controller) activeController = null;
      loading = false;
      refreshing = false;
    }
  }

  function resetFilters() {
    search = "";
    selectedProvider = "all";
    statusFilter = "all";
    capVision = false;
    capTools = false;
    capReasoning = false;
    capPdf = false;
    capAudio = false;
    showAllRows = false;
  }

  function openInspector(model) {
    inspected = model;
    pingResult = null;
  }

  function closeInspector() {
    inspected = null;
    pingResult = null;
  }

  async function runLivePing() {
    if (!inspected || pinging) return;
    pinging = true;
    pingResult = null;
    try {
      pingResult = await pingModel(inspected.id);
    } catch (err) {
      pingResult = {
        ok: false,
        status: 0,
        latencyMs: 0,
        error: err instanceof Error ? err.message : "Live ping failed",
        note: null,
      };
    } finally {
      pinging = false;
    }
  }

  function handleWindowKeydown(e) {
    if (inspected) return;
    const tag = e.target?.tagName;
    const isTyping = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || e.target?.isContentEditable;
    if ((e.key === "k" && (e.metaKey || e.ctrlKey)) || (e.key === "/" && !isTyping)) {
      e.preventDefault();
      searchInputEl?.focus();
    }
  }

  function providerDotClass(provStatus) {
    if (provStatus === "operational") return "bg-emerald-500";
    if (provStatus === "cooldown") return "bg-amber-500";
    if (provStatus === "degraded") return "bg-red-500";
    return "bg-gray-400";
  }

  onMount(() => {
    origin = window.location.origin;
    void load(false);
    pollTimer = setInterval(() => void load(true), 30_000);
    tickTimer = setInterval(() => {
      nowTick = Date.now();
    }, 1000);
  });

  onDestroy(() => {
    if (activeController) activeController.abort();
    if (pollTimer) clearInterval(pollTimer);
    if (tickTimer) clearInterval(tickTimer);
  });
</script>

<svelte:head>
  <title>9Router — Public Model Status</title>
</svelte:head>

<svelte:window onkeydown={handleWindowKeydown} />

<div class="min-h-dvh bg-bg lg-stage lg-app-shell text-text-main flex flex-col overflow-x-clip">
  <!-- Sticky Liquid Glass dispatch bar -->
  <header class="sticky top-0 z-30 lg-glass-strong border-b border-border">
    <div class="mx-auto flex h-14 max-w-7xl items-center justify-between gap-3 px-4 sm:px-6">
      <div class="flex min-w-0 items-center gap-3">
        <a href="/status" class="flex items-center gap-2.5 shrink-0">
          <div class="flex items-center justify-center size-8 rounded-[10px] bg-gradient-to-br from-brand-500 to-brand-700 text-white shadow-[var(--shadow-soft)]">
            <span aria-hidden="true" class="material-symbols-outlined text-[18px]">hub</span>
          </div>
          <span class="text-sm font-semibold tracking-tight text-text-main">9Router</span>
        </a>

        {#if status?.version}
          <span class="hidden sm:inline-flex items-center rounded-full px-2 py-0.5 font-mono text-[11px] text-text-muted lg-inset tabular-nums">
            v{status.version}
          </span>
        {/if}

        <div class="hidden md:flex items-center">
          <Badge variant={gatewayMeta.variant} size="sm" dot>
            {gatewayMeta.label}
          </Badge>
        </div>
      </div>

      <div class="flex items-center gap-2">
        <a
          href="/landing"
          class="hidden sm:inline-flex items-center gap-1 rounded-full px-3 h-8 text-xs font-medium text-text-muted hover:text-text-main hover:bg-black/[0.04] dark:hover:bg-white/[0.08] transition-colors"
        >
          Overview
        </a>

        <HeaderLanguage />
        <ThemeToggle />

        {#if canEnterDashboard}
          <a
            href="/dashboard"
            class="lg-btn inline-flex items-center gap-1.5 h-8 px-3.5 rounded-full bg-[#e56a4a] hover:bg-[#c24a2f] text-white text-xs font-semibold transition-all whitespace-nowrap"
          >
            <span>Open Dashboard</span>
            <span aria-hidden="true" class="material-symbols-outlined text-[15px]">arrow_forward</span>
          </a>
        {:else}
          <a
            href="/login"
            class="lg-btn inline-flex items-center gap-1.5 h-8 px-3.5 rounded-full bg-[#e56a4a] hover:bg-[#c24a2f] text-white text-xs font-semibold transition-all whitespace-nowrap"
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[14px]">lock</span>
            <span>Sign In</span>
          </a>
        {/if}
      </div>
    </div>
  </header>

  <main class="mx-auto w-full max-w-7xl flex-1 space-y-6 px-4 py-7 sm:px-6">
    <!-- Page header & live telemetry controls -->
    <section class="flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
      <div class="max-w-2xl">
        <div class="mb-2.5 md:hidden">
          <Badge variant={gatewayMeta.variant} size="sm" dot>
            {gatewayMeta.label}
          </Badge>
        </div>
        <h1 class="text-2xl sm:text-[1.75rem] font-semibold tracking-tight text-text-main">
          Public Model Status
        </h1>
        <p class="mt-1.5 text-sm text-text-muted max-w-[65ch]">
          Live availability, cooldown timers, capabilities, and drop-in endpoints for this 9Router gateway. No credentials or account identifiers are exposed.
        </p>
      </div>

      <div class="flex flex-wrap items-center gap-2 text-xs">
        <div
          class="inline-flex items-center gap-1.5 h-8 rounded-full px-3 lg-inset font-mono text-text-main tabular-nums"
          title="Gateway uptime since last start"
        >
          <span aria-hidden="true" class="material-symbols-outlined text-[15px] text-primary">schedule</span>
          <span>Uptime {liveUptime}</span>
        </div>

        {#if lastUpdatedLabel}
          <span class="hidden sm:inline-flex items-center h-8 px-2 text-text-muted tabular-nums">
            Updated {lastUpdatedLabel}
          </span>
        {/if}

        <Button
          variant="secondary"
          size="sm"
          icon="refresh"
          loading={refreshing}
          disabled={refreshing}
          onclick={() => load(true)}
        >
          Refresh
        </Button>
      </div>
    </section>

    {#if error}
      <div
        role="alert"
        class="flex flex-wrap items-center justify-between gap-3 rounded-[16px] border border-red-500/30 bg-red-500/10 px-4 py-3 text-sm text-red-700 dark:text-red-300"
      >
        <div class="flex items-center gap-2.5">
          <span aria-hidden="true" class="material-symbols-outlined text-[18px]">error</span>
          <span>{error}</span>
        </div>
        <Button variant="secondary" size="sm" onclick={() => load(false)}>
          Retry
        </Button>
      </div>
    {/if}

    {#if status && !status.configured}
      <div class="flex flex-wrap items-center justify-between gap-3 rounded-[16px] border border-amber-500/30 bg-amber-500/10 px-4 py-3 text-sm">
        <div class="flex items-center gap-2.5 text-text-main">
          <span aria-hidden="true" class="material-symbols-outlined text-[18px] text-amber-600 dark:text-amber-400">monitoring</span>
          <span>
            No upstream provider accounts are connected yet — showing the supported model catalog.
          </span>
        </div>
        <a
          href={canEnterDashboard ? "/dashboard/providers" : "/login"}
          class="inline-flex items-center gap-1.5 h-7 px-3 rounded-full bg-white/75 dark:bg-white/12 border border-border text-xs font-semibold text-text-main hover:bg-white dark:hover:bg-white/18 transition-colors"
        >
          <span>{canEnterDashboard ? "Connect Provider" : "Sign In"}</span>
        </a>
      </div>
    {/if}

    <!-- Unified KPI Metrics Strip -->
    <section
      aria-label="Gateway summary metrics"
      class="lg-surface rounded-[18px] grid grid-cols-2 divide-y divide-border sm:grid-cols-4 sm:divide-x sm:divide-y-0 overflow-hidden"
    >
      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">
          {status?.configured ? "Operational Models" : "Catalog Models"}
        </div>
        <div class="mt-1.5 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-semibold tracking-tight text-text-main">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary?.operationalModels ?? 0)}
            {:else}
              {formatNumber(status?.summary?.totalModels ?? 0)}
            {/if}
          </span>
          {#if !loading && status?.configured}
            <span class="font-mono text-xs text-text-muted">
              / {formatNumber(status.summary?.totalModels ?? 0)}
            </span>
          {/if}
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">
          {status?.configured ? "Active Providers" : "Supported Providers"}
        </div>
        <div class="mt-1.5 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-semibold tracking-tight text-text-main">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary?.activeProviders ?? 0)}
            {:else}
              {formatNumber(status?.summary?.catalogProviders ?? 0)}
            {/if}
          </span>
          <span class="text-xs text-text-muted">
            {status?.configured ? "connected" : "in catalog"}
          </span>
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">Model Combos</div>
        <div class="mt-1.5 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-semibold tracking-tight text-text-main">
            {loading ? "—" : formatNumber(status?.summary?.totalCombos ?? 0)}
          </span>
          <span class="text-xs text-text-muted">pipelines</span>
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">Cooldown / Degraded</div>
        <div class="mt-1.5 flex items-baseline gap-2 tabular-nums">
          {#if loading}
            <span class="text-2xl font-semibold text-text-muted">—</span>
          {:else}
            {@const cooldowns = status?.summary?.cooldownModels ?? 0}
            {@const degraded = status?.summary?.degradedModels ?? 0}
            {@const issues = cooldowns + degraded}
            <span
              class={cn(
                "text-2xl font-semibold tracking-tight",
                issues === 0 && "text-emerald-700 dark:text-emerald-400",
                issues > 0 && degraded === 0 && "text-amber-700 dark:text-amber-400",
                degraded > 0 && "text-red-700 dark:text-red-400"
              )}
            >
              {formatNumber(issues)}
            </span>
            <span class="text-xs text-text-muted">
              {issues === 0 ? "all clear" : "active locks"}
            </span>
          {/if}
        </div>
      </div>
    </section>

    <!-- Public usage aggregate -->
    <section
      aria-label="Public usage summary"
      class="lg-surface rounded-[18px] grid grid-cols-1 divide-y divide-border md:grid-cols-3 md:divide-x md:divide-y-0 overflow-hidden"
    >
      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">Total Overall Usage</div>
        <div class="mt-1.5 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-semibold tracking-tight text-text-main">
            {loading ? "-" : formatNumber(status?.usage?.totalRequests ?? 0)}
          </span>
          <span class="text-xs text-text-muted">requests</span>
        </div>
        {#if !loading}
          <div class="mt-1.5 text-xs text-text-muted tabular-nums">
            {formatCompactNumber(status?.usage?.totalTokens ?? 0)} tokens
            <span class="opacity-45"> · </span>
            {formatUsd(status?.usage?.totalCost ?? 0)} recorded cost
          </div>
        {/if}
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">Top API Key</div>
        {#if loading}
          <div class="mt-2 h-6 w-36 rounded bg-surface-2 animate-pulse"></div>
        {:else if status?.usage?.topApiKey}
          {@const topKey = status.usage.topApiKey}
          <div class="mt-1.5 text-base font-semibold text-text-main truncate" title={topKey.label}>
            {topKey.label}
          </div>
          <div class="mt-1 text-xs text-text-muted tabular-nums">
            {formatNumber(topKey.requests)} requests
            <span class="opacity-45"> · </span>
            {formatCompactNumber(topKey.totalTokens)} tokens
            <span class="opacity-45"> · </span>
            {formatUsd(topKey.cost)}
          </div>
        {:else}
          <div class="mt-1.5 text-sm text-text-muted">No API key usage recorded yet.</div>
        {/if}
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-text-muted">Top Organization</div>
        {#if loading}
          <div class="mt-2 h-6 w-36 rounded bg-surface-2 animate-pulse"></div>
        {:else if status?.usage?.topOrganization}
          {@const topOrg = status.usage.topOrganization}
          <div class="mt-1.5 text-base font-semibold text-text-main truncate" title={topOrg.label}>
            {topOrg.label}
          </div>
          <div class="mt-1 text-xs text-text-muted tabular-nums">
            {formatNumber(topOrg.requests)} requests
            <span class="opacity-45"> · </span>
            {formatCompactNumber(topOrg.totalTokens)} tokens
            <span class="opacity-45"> · </span>
            {formatUsd(topOrg.cost)}
          </div>
        {:else}
          <div class="mt-1.5 text-sm text-text-muted">No organization usage recorded yet.</div>
        {/if}
      </div>
    </section>

    <!-- Provider Health Filter Rail -->
    {#if status && status.providers?.length > 0}
      <section aria-label="Filter by provider" class="space-y-2.5">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2.5">
            <h2 class="text-sm font-semibold text-text-main">Providers</h2>
            {#if selectedProviderMeta && status.configured}
              <span class="text-xs text-text-muted tabular-nums">
                {selectedProviderMeta.healthySlots} healthy · {selectedProviderMeta.cooldownSlots} cooldown · {selectedProviderMeta.degradedSlots} degraded
              </span>
            {/if}
          </div>

          <div class="flex items-center gap-3">
            {#if selectedProvider !== "all"}
              <button
                type="button"
                onclick={() => (selectedProvider = "all")}
                class="text-xs font-medium text-primary hover:underline"
              >
                Show all providers
              </button>
            {/if}
            {#if status.providers.length > INITIAL_VISIBLE_PROVIDERS}
              <button
                type="button"
                onclick={() => (showAllProviders = !showAllProviders)}
                class="text-xs font-medium text-text-muted hover:text-text-main transition-colors"
              >
                {showAllProviders
                  ? "Show fewer"
                  : `Show all ${formatNumber(status.providers.length)}`}
              </button>
            {/if}
          </div>
        </div>

        <div class="flex flex-wrap gap-1.5">
          <button
            type="button"
            aria-pressed={selectedProvider === "all"}
            onclick={() => (selectedProvider = "all")}
            class={cn(
              "inline-flex items-center gap-2 rounded-full border px-3 py-1.5 text-xs font-medium transition-all",
              selectedProvider === "all"
                ? "border-brand-500/45 bg-brand-500/12 text-brand-700 dark:text-brand-200"
                : "border-border bg-surface/75 text-text-muted hover:text-text-main hover:border-border"
            )}
          >
            <span>All Providers</span>
            <span class="font-mono text-[11px] opacity-75 tabular-nums">
              {formatNumber(status.summary?.totalModels ?? 0)}
            </span>
          </button>

          {#if (status.summary?.totalCombos ?? 0) > 0}
            <button
              type="button"
              aria-pressed={selectedProvider === "combo"}
              onclick={() => (selectedProvider = selectedProvider === "combo" ? "all" : "combo")}
              class={cn(
                "inline-flex items-center gap-2 rounded-full border px-3 py-1.5 text-xs font-medium transition-all",
                selectedProvider === "combo"
                  ? "border-purple-500/45 bg-purple-500/12 text-purple-700 dark:text-purple-300"
                  : "border-border bg-surface/75 text-text-muted hover:text-text-main"
              )}
            >
              <span aria-hidden="true" class="size-1.5 rounded-full bg-purple-500"></span>
              <span>Combos</span>
              <span class="font-mono text-[11px] opacity-75 tabular-nums">
                {formatNumber(status.summary?.totalCombos ?? 0)}
              </span>
            </button>
          {/if}

          {#each visibleProviders as prov (prov.id)}
            {@const active = selectedProvider === prov.id}
            <button
              type="button"
              aria-pressed={active}
              title={status.configured
                ? `${prov.name}: ${prov.healthySlots} healthy, ${prov.cooldownSlots} cooldown, ${prov.degradedSlots} degraded`
                : `${prov.name}: ${prov.modelCount} models`}
              onclick={() => (selectedProvider = active ? "all" : prov.id)}
              class={cn(
                "inline-flex items-center gap-2 rounded-full border px-3 py-1.5 text-xs font-medium transition-all",
                active
                  ? "border-brand-500/45 bg-brand-500/12 text-brand-700 dark:text-brand-200"
                  : "border-border bg-surface/75 text-text-main hover:bg-surface"
              )}
            >
              <span aria-hidden="true" class={cn("size-1.5 rounded-full shrink-0", providerDotClass(prov.status))}></span>
              {#if prov.icon}
                <span class="inline-flex size-4 shrink-0 items-center justify-center rounded bg-white/95 p-0.5 ring-1 ring-black/5">
                  <ProviderIcon
                    src={prov.icon}
                    alt=""
                    size={13}
                    class="object-contain max-w-[13px] max-h-[13px]"
                    fallbackText={prov.name.slice(0, 2).toUpperCase()}
                  />
                </span>
              {/if}
              <span>{prov.name}</span>
              <span class="font-mono text-[11px] text-text-muted tabular-nums">
                {formatNumber(prov.modelCount)}
              </span>
            </button>
          {/each}
        </div>
      </section>
    {/if}

    <!-- Interactive Model Status Board -->
    <section aria-label="Model Status Table" class="lg-surface rounded-[18px] overflow-hidden">
      <!-- Filter Toolbar -->
      <div class="flex flex-col gap-3 border-b border-border p-4 lg:flex-row lg:items-center lg:justify-between">
        <div class="relative flex-1 lg:max-w-sm">
          <span
            aria-hidden="true"
            class="material-symbols-outlined pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-[18px] text-text-muted"
          >
            search
          </span>
          <input
            bind:this={searchInputEl}
            bind:value={search}
            type="search"
            aria-label="Filter models by ID, provider, or combo member"
            placeholder="Filter by model ID, provider, or combo…"
            class="w-full h-9 pl-9 pr-14 text-sm text-text-main placeholder-text-muted/75 rounded-full lg-inset"
          />
          {#if search}
            <button
              type="button"
              onclick={() => (search = "")}
              aria-label="Clear search"
              class="absolute top-1/2 right-2.5 -translate-y-1/2 flex size-6 items-center justify-center rounded-full text-text-muted hover:text-text-main hover:bg-black/[0.05] dark:hover:bg-white/[0.08]"
            >
              <span aria-hidden="true" class="material-symbols-outlined text-[16px]">close</span>
            </button>
          {:else}
            <kbd class="pointer-events-none hidden sm:inline-flex items-center absolute top-1/2 right-3 -translate-y-1/2 rounded border border-border bg-surface/80 px-1.5 py-0.5 font-mono text-[10px] text-text-muted">
              /
            </kbd>
          {/if}
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <!-- Status filter segmented pills -->
          <div
            role="group"
            aria-label="Filter by status"
            class="inline-flex flex-wrap items-center gap-0.5 rounded-full p-1 lg-inset"
          >
            {#each statusFilterOptions as opt (opt.id)}
              <button
                type="button"
                aria-pressed={statusFilter === opt.id}
                onclick={() => (statusFilter = opt.id)}
                class={cn(
                  "inline-flex items-center gap-1.5 rounded-full px-2.5 h-7 text-xs font-medium transition-all",
                  statusFilter === opt.id
                    ? "bg-white/95 dark:bg-white/14 text-text-main lg-segment-active"
                    : "text-text-muted hover:text-text-main"
                )}
              >
                <span>{opt.label}</span>
                {#if !loading && opt.count > 0 && opt.id !== "all"}
                  <span class="font-mono text-[10px] opacity-70 tabular-nums">{opt.count}</span>
                {/if}
              </button>
            {/each}
          </div>

          <!-- Capability toggles -->
          <div role="group" aria-label="Filter by capability" class="flex flex-wrap items-center gap-1.5">
            {#each [
              { id: "vision", label: "Vision", active: capVision, toggle: () => (capVision = !capVision) },
              { id: "tools", label: "Tools", active: capTools, toggle: () => (capTools = !capTools) },
              { id: "reasoning", label: "Reasoning", active: capReasoning, toggle: () => (capReasoning = !capReasoning) },
              { id: "pdf", label: "PDF", active: capPdf, toggle: () => (capPdf = !capPdf) },
              { id: "audio", label: "Audio", active: capAudio, toggle: () => (capAudio = !capAudio) },
            ] as cap (cap.id)}
              <button
                type="button"
                aria-pressed={cap.active}
                onclick={cap.toggle}
                class={cn(
                  "h-7 rounded-full border px-2.5 text-xs font-medium transition-colors",
                  cap.active
                    ? "border-brand-500/45 bg-brand-500/12 text-brand-700 dark:text-brand-200"
                    : "border-border bg-surface/65 text-text-muted hover:text-text-main"
                )}
              >
                {cap.label}
              </button>
            {/each}

            {#if hasActiveFilters}
              <button
                type="button"
                onclick={resetFilters}
                class="h-7 rounded-full px-2.5 text-xs font-semibold text-primary hover:bg-brand-500/10 transition-colors"
              >
                Reset
              </button>
            {/if}
          </div>
        </div>
      </div>

      <!-- Table status meta bar -->
      <div class="flex items-center justify-between border-b border-border bg-surface-2/40 px-4 py-2 text-xs text-text-muted">
        <span class="tabular-nums">
          Showing <strong class="font-semibold text-text-main">{formatNumber(visibleModels.length)}</strong> of
          <strong class="font-semibold text-text-main">{formatNumber(filteredModels.length)}</strong> matching models
        </span>
        <span class="hidden sm:inline">Select any model to inspect limits, snippets, and live ping</span>
      </div>

      {#if loading}
        <div class="divide-y divide-border" aria-busy="true" aria-label="Loading model statuses">
          {#each [1, 2, 3, 4, 5, 6] as idx (idx)}
            <div class="flex items-center justify-between gap-4 px-4 py-3.5">
              <div class="flex items-center gap-3">
                <div class="size-6 rounded-md bg-surface-2 animate-pulse"></div>
                <div class="h-4 w-52 rounded bg-surface-2 animate-pulse"></div>
              </div>
              <div class="hidden sm:block h-4 w-24 rounded bg-surface-2 animate-pulse"></div>
              <div class="hidden md:block h-4 w-20 rounded bg-surface-2 animate-pulse"></div>
              <div class="h-5 w-20 rounded-full bg-surface-2 animate-pulse"></div>
            </div>
          {/each}
        </div>
      {:else if filteredModels.length === 0}
        <div class="px-6 py-14 text-center">
          <div class="mx-auto mb-3 flex size-10 items-center justify-center rounded-full lg-inset text-text-muted">
            <span aria-hidden="true" class="material-symbols-outlined text-[20px]">filter_alt_off</span>
          </div>
          <p class="text-sm font-semibold text-text-main">No models match the active filters</p>
          <p class="mt-1 text-xs text-text-muted">
            Clear your search query, provider selection, or capability toggles to see all gateway models.
          </p>
          {#if hasActiveFilters}
            <div class="mt-4">
              <Button variant="secondary" size="sm" onclick={resetFilters}>
                Clear filters
              </Button>
            </div>
          {/if}
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-sm">
            <thead>
              <tr class="border-b border-border bg-surface-2/35 text-[11px] font-semibold tracking-wide text-text-muted uppercase">
                <th class="px-4 py-2.5">Model ID</th>
                <th class="hidden px-3 py-2.5 sm:table-cell">Provider</th>
                <th class="hidden px-3 py-2.5 md:table-cell">Context / Out</th>
                <th class="hidden px-3 py-2.5 lg:table-cell">Capabilities</th>
                <th class="px-3 py-2.5 text-right">Status</th>
                <th class="w-20 px-3 py-2.5 text-right"><span class="sr-only">Actions</span></th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each visibleModels as model (model.id)}
                {@const modelMeta = getModelStatusMeta(model.status)}
                {@const rem = model.status === "cooldown" ? getLiveRemainingMs(model, nowTick) : null}
                {@const isSelected = inspected?.id === model.id}
                <tr
                  onclick={() => openInspector(model)}
                  class={cn(
                    "group cursor-pointer transition-colors",
                    isSelected
                      ? "bg-brand-500/8"
                      : "hover:bg-black/[0.025] dark:hover:bg-white/[0.035]"
                  )}
                >
                  <td class="px-4 py-3">
                    <div class="flex items-start gap-2.5">
                      {#if model.isCombo}
                        <span
                          aria-hidden="true"
                          class="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-purple-500/12 text-purple-700 dark:text-purple-300"
                        >
                          <span class="material-symbols-outlined text-[15px]">layers</span>
                        </span>
                      {:else}
                        <span class="mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-white/95 p-0.5 ring-1 ring-black/6">
                          <ProviderIcon
                            src={model.icon || model.providerIcon}
                            providerId={model.icon ? undefined : model.provider}
                            alt=""
                            size={18}
                            class="object-contain max-w-[18px] max-h-[18px]"
                            fallbackText={(model.providerName || model.provider || "?").slice(0, 2).toUpperCase()}
                          />
                        </span>
                      {/if}

                      <div class="min-w-0">
                        <div class="flex flex-wrap items-center gap-1.5">
                          <button
                            type="button"
                            onclick={(e) => {
                              e.stopPropagation();
                              openInspector(model);
                            }}
                            class="text-left font-mono text-[13px] font-medium text-text-main hover:text-primary transition-colors break-all"
                          >
                            {model.id}
                          </button>
                          {#if model.isCombo}
                            <span class="inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-semibold bg-purple-500/12 text-purple-700 dark:text-purple-300">
                              Combo
                            </span>
                          {/if}
                        </div>

                        <div class="mt-0.5 text-xs text-text-muted sm:hidden">
                          {model.providerName}
                          {#if model.contextLength}
                            · {formatContext(model.contextLength)} ctx
                          {/if}
                        </div>

                        {#if model.isCombo && model.comboMembers?.length > 0}
                          <div class="mt-0.5 max-w-[220px] truncate font-mono text-[11px] text-text-muted sm:max-w-md">
                            {model.comboMembers.join(" → ")}
                          </div>
                        {/if}
                      </div>
                    </div>
                  </td>

                  <td class="hidden px-3 py-3 text-xs text-text-muted sm:table-cell">
                    <span class="inline-flex items-center gap-1.5">
                      {#if !model.isCombo && model.providerIcon}
                        <span class="inline-flex size-4 shrink-0 items-center justify-center rounded bg-white/95 p-0.5 ring-1 ring-black/5">
                          <ProviderIcon
                            src={model.providerIcon}
                            alt=""
                            size={12}
                            class="object-contain max-w-[12px] max-h-[12px]"
                            fallbackText={(model.providerName || "?").slice(0, 2).toUpperCase()}
                          />
                        </span>
                      {/if}
                      <span class="text-text-main/85">{model.providerName}</span>
                    </span>
                  </td>

                  <td class="hidden px-3 py-3 font-mono text-xs text-text-muted tabular-nums md:table-cell whitespace-nowrap">
                    {#if model.contextLength || model.maxOutput}
                      <span class="text-text-main">{formatContext(model.contextLength)}</span>
                      <span class="opacity-45"> / </span>
                      <span>{formatContext(model.maxOutput)}</span>
                    {:else}
                      —
                    {/if}
                  </td>

                  <td class="hidden px-3 py-3 lg:table-cell">
                    <div class="flex flex-wrap gap-1">
                      {#if model.capabilities?.reasoning}
                        <span class="rounded-full bg-brand-500/10 px-2 py-0.5 text-[10px] font-semibold text-brand-700 dark:text-brand-300">
                          Reasoning
                        </span>
                      {/if}
                      {#if model.capabilities?.vision}
                        <span class="rounded-full bg-surface-2 px-2 py-0.5 text-[10px] font-medium text-text-muted">
                          Vision
                        </span>
                      {/if}
                      {#if model.capabilities?.tools}
                        <span class="rounded-full bg-surface-2 px-2 py-0.5 text-[10px] font-medium text-text-muted">
                          Tools
                        </span>
                      {/if}
                      {#if model.capabilities?.pdf}
                        <span class="rounded-full bg-surface-2 px-2 py-0.5 text-[10px] font-medium text-text-muted">
                          PDF
                        </span>
                      {/if}
                      {#if model.capabilities?.audioInput}
                        <span class="rounded-full bg-surface-2 px-2 py-0.5 text-[10px] font-medium text-text-muted">
                          Audio
                        </span>
                      {/if}
                      {#if model.capabilities?.videoInput}
                        <span class="rounded-full bg-surface-2 px-2 py-0.5 text-[10px] font-medium text-text-muted">
                          Video
                        </span>
                      {/if}
                    </div>
                  </td>

                  <td class="px-3 py-3 text-right whitespace-nowrap">
                    <div class="inline-flex flex-col items-end gap-0.5">
                      <Badge variant={modelMeta.variant} size="sm" dot>
                        {modelMeta.label}
                      </Badge>
                      {#if rem !== null && rem > 0}
                        <span class="font-mono text-[10px] text-amber-700 dark:text-amber-400 tabular-nums">
                          {formatRemaining(rem)} left
                        </span>
                      {/if}
                    </div>
                  </td>

                  <td class="px-3 py-3 text-right whitespace-nowrap">
                    <div class="inline-flex items-center gap-1">
                      <button
                        type="button"
                        title="Copy model ID"
                        aria-label={`Copy ${model.id}`}
                        onclick={(e) => {
                          e.stopPropagation();
                          clip.copy(model.id, `row:${model.id}`);
                        }}
                        class="hidden sm:inline-flex size-7 items-center justify-center rounded-full text-text-muted hover:text-text-main hover:bg-black/[0.05] dark:hover:bg-white/[0.08] transition-colors"
                      >
                        <span aria-hidden="true" class="material-symbols-outlined text-[15px]">
                          {clip.copied === `row:${model.id}` ? "check" : "content_copy"}
                        </span>
                      </button>
                      <span
                        aria-hidden="true"
                        class="material-symbols-outlined text-[18px] text-text-muted transition-transform group-hover:translate-x-0.5 group-hover:text-text-main"
                      >
                        chevron_right
                      </span>
                    </div>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>

        {#if filteredModels.length > INITIAL_VISIBLE_ROWS}
          <div class="border-t border-border bg-surface-2/30 px-4 py-3 text-center">
            <Button
              variant="secondary"
              size="sm"
              onclick={() => (showAllRows = !showAllRows)}
            >
              {showAllRows
                ? `Show first ${INITIAL_VISIBLE_ROWS} models`
                : `Show all ${formatNumber(filteredModels.length)} matching models`}
            </Button>
          </div>
        {/if}
      {/if}
    </section>

    <!-- Gateway Endpoints & CLI/SDK Environment Strip -->
    <section aria-label="Gateway endpoints and SDK setup" class="grid gap-5 lg:grid-cols-5">
      <div class="lg-surface rounded-[18px] min-w-0 overflow-hidden lg:col-span-3">
        <div class="flex items-center justify-between gap-3 border-b border-border px-5 py-3.5">
          <h2 class="text-sm font-semibold text-text-main">Drop-in Gateway Endpoints</h2>
          <span class="font-mono text-xs text-text-muted truncate">{origin}</span>
        </div>
        <div class="divide-y divide-border">
          {#each status?.endpoints ?? [] as ep (ep.path)}
            {@const fullUrl = `${origin}${ep.path}`}
            <div class="flex items-center justify-between gap-3 px-5 py-3 text-xs">
              <div class="min-w-0">
                <div class="flex items-center gap-2">
                  <span class="rounded-md px-1.5 py-0.5 font-mono text-[10px] font-semibold bg-brand-500/12 text-brand-700 dark:text-brand-300">
                    {ep.method}
                  </span>
                  <span class="font-medium text-text-main">{ep.protocol}</span>
                </div>
                <code class="mt-1 block truncate font-mono text-[12px] text-text-muted">
                  {ep.path}
                </code>
              </div>
              <button
                type="button"
                onclick={() => clip.copy(fullUrl, `ep:${ep.path}`)}
                class="inline-flex shrink-0 items-center gap-1.5 h-7 px-3 rounded-full border border-border bg-white/60 dark:bg-white/8 hover:bg-white dark:hover:bg-white/14 text-xs font-medium text-text-main transition-colors"
              >
                <span aria-hidden="true" class="material-symbols-outlined text-[14px]">
                  {clip.copied === `ep:${ep.path}` ? "check" : "content_copy"}
                </span>
                <span>{clip.copied === `ep:${ep.path}` ? "Copied" : "Copy"}</span>
              </button>
            </div>
          {/each}
        </div>
      </div>

      <div class="lg-surface rounded-[18px] flex min-w-0 flex-col overflow-hidden lg:col-span-2">
        <div class="flex items-center justify-between gap-3 border-b border-border px-5 py-3.5">
          <h2 class="text-sm font-semibold text-text-main">CLI &amp; SDK Environment</h2>
          <button
            type="button"
            onclick={() => clip.copy(cliEnvBlock, "env")}
            class="inline-flex items-center gap-1.5 h-7 px-2.5 rounded-full text-xs font-medium text-text-muted hover:text-text-main hover:bg-black/[0.04] dark:hover:bg-white/[0.08] transition-colors"
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[14px]">
              {clip.copied === "env" ? "check" : "content_copy"}
            </span>
            <span>{clip.copied === "env" ? "Copied" : "Copy"}</span>
          </button>
        </div>
        <div class="flex flex-1 flex-col justify-between gap-4 p-5">
          <p class="text-xs leading-relaxed text-text-muted">
            Point OpenAI SDKs, Anthropic SDKs, Claude Code, or Codex CLI at this 9Router gateway. Upstream credentials remain isolated on the host.
          </p>

          <pre class="overflow-x-auto rounded-[12px] lg-inset p-3.5 font-mono text-[11.5px] leading-relaxed text-text-main"><code>{cliEnvBlock}</code></pre>

          <div class="flex flex-wrap items-center justify-between gap-2 text-xs text-text-muted">
            <span>Loopback calls work without an API key by default.</span>
            <a
              href={canEnterDashboard ? "/dashboard/endpoint" : "/login"}
              class="font-semibold text-primary hover:underline"
            >
              Manage keys
            </a>
          </div>
        </div>
      </div>
    </section>
  </main>

  <footer class="mt-8 border-t border-border bg-surface/40">
    <div class="mx-auto flex max-w-7xl flex-wrap items-center justify-between gap-3 px-4 py-4 text-xs text-text-muted sm:px-6">
      <div class="flex items-center gap-2">
        <span class="font-semibold text-text-main">9Router</span>
        <span>·</span>
        <span>Rust Native AI Gateway</span>
      </div>
      <div class="flex flex-wrap items-center gap-4">
        <span class="font-mono text-[11px]">No raw keys or credentials exposed on public status</span>
        <a href="/landing" class="hover:text-text-main transition-colors">Overview</a>
        <a href={canEnterDashboard ? "/dashboard" : "/login"} class="font-semibold text-primary hover:underline">
          {canEnterDashboard ? "Open Dashboard" : "Sign In"}
        </a>
      </div>
    </div>
  </footer>
</div>

<!-- Slide-over Model Inspector Drawer -->
<Drawer
  isOpen={Boolean(inspected)}
  onClose={closeInspector}
  title="Model Inspector"
  width="lg"
>
  {#if inspected}
    {@const inspectedMeta = getModelStatusMeta(inspected.status)}
    {@const inspectedRem = inspected.status === "cooldown" ? getLiveRemainingMs(inspected, nowTick) : null}

    <div class="space-y-5">
      <!-- Identity header -->
      <div class="flex items-start gap-3.5">
        {#if inspected.isCombo}
          <span
            aria-hidden="true"
            class="mt-0.5 inline-flex size-10 shrink-0 items-center justify-center rounded-xl bg-purple-500/12 text-purple-700 dark:text-purple-300"
          >
            <span class="material-symbols-outlined text-[22px]">layers</span>
          </span>
        {:else}
          <span class="mt-0.5 inline-flex size-10 shrink-0 items-center justify-center rounded-xl bg-white/95 p-1.5 ring-1 ring-black/8">
            <ProviderIcon
              src={inspected.icon || inspected.providerIcon}
              providerId={inspected.icon ? undefined : inspected.provider}
              alt=""
              size={28}
              class="object-contain max-w-[28px] max-h-[28px]"
              fallbackText={(inspected.providerName || inspected.provider || "?").slice(0, 2).toUpperCase()}
            />
          </span>
        {/if}

        <div class="min-w-0 flex-1">
          <div class="flex flex-wrap items-center gap-2">
            <Badge variant={inspectedMeta.variant} size="sm" dot>
              {inspectedMeta.label}
            </Badge>
            {#if inspected.isCombo}
              <span class="inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-semibold bg-purple-500/12 text-purple-700 dark:text-purple-300">
                Combo
              </span>
            {/if}
          </div>
          <h3 class="mt-2 break-all font-mono text-base font-semibold text-text-main">
            {inspected.id}
          </h3>
          <p class="mt-0.5 text-xs text-text-muted">
            {inspected.providerName}
            {#if inspectedRem !== null && inspectedRem > 0}
              · Cooldown resets in
              <strong class="font-mono text-amber-700 dark:text-amber-400 tabular-nums">
                {formatRemaining(inspectedRem)}
              </strong>
            {/if}
          </p>
        </div>
      </div>

      <!-- Quick Actions -->
      <div class="flex flex-wrap items-center gap-2">
        <Button
          variant="primary"
          size="sm"
          icon={clip.copied === `drawer:${inspected.id}` ? "check" : "content_copy"}
          onclick={() => clip.copy(inspected.id, `drawer:${inspected.id}`)}
        >
          {clip.copied === `drawer:${inspected.id}` ? "Copied Model ID" : "Copy Model ID"}
        </Button>

        {#if canEnterDashboard}
          <Button
            variant="secondary"
            size="sm"
            icon="bolt"
            loading={pinging}
            disabled={pinging}
            onclick={runLivePing}
          >
            {pinging ? "Pinging…" : "Live Ping"}
          </Button>
          <a
            href="/dashboard/translator"
            class="inline-flex items-center gap-1.5 h-7 px-3 rounded-full border border-border bg-white/50 dark:bg-white/10 hover:bg-white/75 dark:hover:bg-white/15 text-xs font-semibold text-text-main transition-colors"
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[15px]">translate</span>
            <span>Translator</span>
          </a>
        {:else}
          <a
            href="/login"
            class="inline-flex items-center gap-1.5 h-7 px-3 rounded-full border border-border bg-white/50 dark:bg-white/10 hover:bg-white/75 dark:hover:bg-white/15 text-xs font-semibold text-text-main transition-colors"
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[14px]">lock</span>
            <span>Sign in to Live Ping</span>
          </a>
        {/if}
      </div>

      {#if pingResult}
        <div
          role="status"
          class={cn(
            "rounded-[14px] border px-3.5 py-2.5 text-xs",
            pingResult.ok
              ? "border-emerald-500/30 bg-emerald-500/10 text-emerald-800 dark:text-emerald-300"
              : "border-red-500/30 bg-red-500/10 text-red-800 dark:text-red-300"
          )}
        >
          {#if pingResult.ok}
            <strong class="font-semibold">Live Ping OK</strong> — HTTP {pingResult.status} in
            <span class="font-mono tabular-nums">{pingResult.latencyMs}ms</span>
            {#if pingResult.note}
              <span class="opacity-85"> ({pingResult.note})</span>
            {/if}
          {:else}
            <strong class="font-semibold">Ping failed</strong> (HTTP {pingResult.status}):
            {pingResult.error || "Unknown error"}
          {/if}
        </div>
      {/if}

      <!-- Limits & Specs -->
      <div class="grid grid-cols-2 gap-3">
        <div class="rounded-[14px] lg-inset px-4 py-3">
          <div class="text-[11px] font-medium text-text-muted">Context Window</div>
          <div class="mt-0.5 font-mono text-base font-semibold text-text-main tabular-nums">
            {formatContext(inspected.contextLength)}
          </div>
        </div>
        <div class="rounded-[14px] lg-inset px-4 py-3">
          <div class="text-[11px] font-medium text-text-muted">Max Output</div>
          <div class="mt-0.5 font-mono text-base font-semibold text-text-main tabular-nums">
            {formatContext(inspected.maxOutput)}
          </div>
        </div>
      </div>

      {#if inspected.isCombo && inspected.comboMembers?.length > 0}
        <div>
          <h4 class="text-xs font-semibold tracking-wide text-text-muted uppercase">
            Routing Pipeline Order
          </h4>
          <ol class="mt-2.5 space-y-1.5">
            {#each inspected.comboMembers as member, idx (`${member}-${idx}`)}
              {@const memberStatus = modelStatusById.get(member)}
              {@const memberMeta = memberStatus ? getModelStatusMeta(memberStatus) : null}
              <li class="flex items-center justify-between gap-2.5 rounded-[12px] lg-inset px-3 py-2 text-xs">
                <div class="flex min-w-0 items-center gap-2.5">
                  <span class="flex size-5 shrink-0 items-center justify-center rounded-full bg-brand-500/14 font-mono text-[11px] font-semibold text-brand-700 dark:text-brand-300 tabular-nums">
                    {idx + 1}
                  </span>
                  <span class="truncate font-mono text-text-main">{member}</span>
                </div>
                {#if memberMeta}
                  <Badge variant={memberMeta.variant} size="sm" dot>
                    {memberMeta.label}
                  </Badge>
                {/if}
              </li>
            {/each}
          </ol>
        </div>
      {:else}
        <div>
          <h4 class="text-xs font-semibold tracking-wide text-text-muted uppercase">
            Declared Capabilities
          </h4>
          <div class="mt-2.5 grid grid-cols-2 sm:grid-cols-3 gap-2 text-xs">
            {#each [
              { label: "Tools", on: inspected.capabilities?.tools },
              { label: "Vision", on: inspected.capabilities?.vision },
              { label: "Reasoning", on: inspected.capabilities?.reasoning },
              { label: "PDF Input", on: inspected.capabilities?.pdf },
              { label: "Audio In", on: inspected.capabilities?.audioInput },
              { label: "Video In", on: inspected.capabilities?.videoInput },
            ] as cap (cap.label)}
              <div
                class={cn(
                  "flex items-center justify-between rounded-[12px] border px-3 py-2",
                  cap.on
                    ? "border-border bg-surface text-text-main"
                    : "border-border/60 bg-surface-2/40 text-text-muted opacity-65"
                )}
              >
                <span>{cap.label}</span>
                <span
                  aria-hidden="true"
                  class={cn(
                    "material-symbols-outlined text-[15px]",
                    cap.on ? "text-emerald-600 dark:text-emerald-400" : "text-text-muted"
                  )}
                >
                  {cap.on ? "check" : "close"}
                </span>
              </div>
            {/each}
          </div>
        </div>
      {/if}

      <div>
        <h4 class="mb-2.5 text-xs font-semibold tracking-wide text-text-muted uppercase">
          Quick Request Snippets
        </h4>
        <StatusCodeSnippets modelId={inspected.id} {origin} />
      </div>
    </div>
  {/if}
</Drawer>
