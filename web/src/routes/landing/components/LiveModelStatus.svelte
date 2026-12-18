<script>
  import { onMount, onDestroy } from "svelte";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import {
    fetchPublicStatus,
    formatContext,
    formatNumber,
    formatRemaining,
    formatUptime,
    getGatewayStatusMeta,
    getLiveRemainingMs,
    getModelStatusMeta,
  } from "$lib/shared/utils/publicStatus";

  const PREVIEW_LIMIT = 10;

  let status = $state(null);
  let loading = $state(true);
  let refreshing = $state(false);
  let error = $state("");
  let lastUpdated = $state(null);
  let nowTick = $state(Date.now());

  let search = $state("");
  let selectedProvider = $state("all");
  let statusFilter = $state("all");

  const clip = useCopyToClipboard(1600);

  let pollTimer = null;
  let tickTimer = null;
  let activeController = null;

  const gatewayMeta = $derived(getGatewayStatusMeta(status?.gatewayStatus));

  const liveUptime = $derived.by(() => {
    if (!status) return "—";
    const elapsed = lastUpdated ? Math.max(0, Math.floor((nowTick - lastUpdated.getTime()) / 1000)) : 0;
    return formatUptime((status.uptimeSeconds ?? 0) + elapsed);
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
      if (q) {
        const matchId = m.id.toLowerCase().includes(q);
        const matchProv =
          (m.providerName || "").toLowerCase().includes(q) ||
          (m.provider || "").toLowerCase().includes(q);
        if (!matchId && !matchProv) return false;
      }
      return true;
    });
  });

  const previewModels = $derived(filteredModels.slice(0, PREVIEW_LIMIT));

  async function load(silent = false) {
    if (activeController) activeController.abort();
    const controller = new AbortController();
    activeController = controller;

    if (silent) refreshing = true;
    else loading = true;
    error = "";

    try {
      const st = await fetchPublicStatus(controller.signal);
      if (controller.signal.aborted) return;
      status = st;
      lastUpdated = new Date();
    } catch (err) {
      if (err?.name === "AbortError") return;
      error = err instanceof Error ? err.message : "Unable to load live status";
    } finally {
      if (activeController === controller) activeController = null;
      loading = false;
      refreshing = false;
    }
  }

  function statusPillClasses(st) {
    switch (st) {
      case "operational":
        return "border-emerald-500/30 bg-emerald-500/12 text-emerald-300";
      case "cooldown":
      case "partial":
        return "border-amber-500/30 bg-amber-500/12 text-amber-300";
      case "degraded":
        return "border-red-500/30 bg-red-500/12 text-red-300";
      case "unconfigured":
        return "border-sky-500/30 bg-sky-500/12 text-sky-300";
      default:
        return "border-white/15 bg-white/8 text-white/75";
    }
  }

  function dotColorClass(st) {
    switch (st) {
      case "operational":
        return "bg-emerald-400";
      case "cooldown":
      case "partial":
        return "bg-amber-400";
      case "degraded":
        return "bg-red-400";
      case "unconfigured":
        return "bg-sky-400";
      default:
        return "bg-white/45";
    }
  }

  onMount(() => {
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

<section class="py-24 px-6" id="status" aria-label="Live Model Status">
  <div class="max-w-7xl mx-auto">
    <!-- Section header -->
    <div class="flex flex-col gap-5 lg:flex-row lg:items-end lg:justify-between mb-8">
      <div>
        <div class="flex flex-wrap items-center gap-3 mb-3">
          <span
            class={`inline-flex items-center gap-2 rounded-full border px-3 py-1 text-xs font-semibold ${statusPillClasses(status?.gatewayStatus)}`}
          >
            <span aria-hidden="true" class={`size-1.5 rounded-full ${dotColorClass(status?.gatewayStatus)}`}></span>
            <span>{gatewayMeta.label}</span>
          </span>
          {#if status}
            <span class="font-mono text-xs text-white/55 tabular-nums">
              Uptime {liveUptime}
            </span>
          {/if}
        </div>
        <h2 class="text-3xl md:text-4xl font-bold text-white">Live Model Status</h2>
        <p class="mt-2.5 text-white/60 max-w-2xl text-base">
          Real-time availability, cooldown timers, and routable models served by this 9Router gateway — strictly redacted with zero credentials exposed.
        </p>
      </div>

      <div class="flex flex-wrap items-center gap-2.5">
        <button
          type="button"
          disabled={refreshing}
          onclick={() => load(true)}
          class="inline-flex items-center gap-1.5 h-10 px-4 rounded-lg border border-[#3a3a3a] bg-[#262626] hover:bg-[#2f2f2f] text-sm font-medium text-white/85 transition-colors disabled:opacity-50"
        >
          <span
            aria-hidden="true"
            class={`material-symbols-outlined text-[17px] ${refreshing ? "animate-spin" : ""}`}
          >
            refresh
          </span>
          <span>Refresh</span>
        </button>

        <a
          href="/status"
          class="inline-flex items-center gap-2 h-10 px-5 rounded-lg bg-[#e56a4a] hover:bg-[#c24a2f] text-white text-sm font-semibold transition-colors"
        >
          <span>Open Full Status Board</span>
          <span aria-hidden="true" class="material-symbols-outlined text-[17px]">arrow_forward</span>
        </a>
      </div>
    </div>

    {#if error}
      <div
        role="alert"
        class="mb-6 flex flex-wrap items-center justify-between gap-3 rounded-xl border border-red-500/35 bg-red-500/10 px-4 py-3 text-sm text-red-200"
      >
        <div class="flex items-center gap-2">
          <span aria-hidden="true" class="material-symbols-outlined text-[18px]">error</span>
          <span>{error}</span>
        </div>
        <button
          type="button"
          onclick={() => load(false)}
          class="rounded-lg border border-red-400/35 px-3 py-1 text-xs font-semibold text-white hover:bg-red-500/20 transition-colors"
        >
          Retry
        </button>
      </div>
    {/if}

    <!-- Unified KPI Bar -->
    <div class="grid grid-cols-2 md:grid-cols-4 divide-y md:divide-y-0 md:divide-x divide-[#3a3a3a] rounded-xl border border-[#3a3a3a] bg-[#262626] overflow-hidden mb-5">
      <div class="px-5 py-4">
        <div class="text-xs font-medium text-white/55">
          {status?.configured ? "Operational Models" : "Catalog Models"}
        </div>
        <div class="mt-1 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-bold text-white">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary?.operationalModels ?? 0)}
            {:else}
              {formatNumber(status?.summary?.totalModels ?? 0)}
            {/if}
          </span>
          {#if !loading && status?.configured}
            <span class="font-mono text-xs text-white/45">/ {formatNumber(status.summary?.totalModels ?? 0)}</span>
          {/if}
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-white/55">
          {status?.configured ? "Active Providers" : "Supported Providers"}
        </div>
        <div class="mt-1 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-bold text-white">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary?.activeProviders ?? 0)}
            {:else}
              {formatNumber(status?.summary?.catalogProviders ?? 0)}
            {/if}
          </span>
          <span class="text-xs text-white/45">{status?.configured ? "connected" : "in catalog"}</span>
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-white/55">Model Combos</div>
        <div class="mt-1 flex items-baseline gap-2 tabular-nums">
          <span class="text-2xl font-bold text-white">
            {loading ? "—" : formatNumber(status?.summary?.totalCombos ?? 0)}
          </span>
          <span class="text-xs text-white/45">pipelines</span>
        </div>
      </div>

      <div class="px-5 py-4">
        <div class="text-xs font-medium text-white/55">Cooldown / Degraded</div>
        <div class="mt-1 flex items-baseline gap-2 tabular-nums">
          {#if loading}
            <span class="text-2xl font-bold text-white/45">—</span>
          {:else}
            {@const degraded = status?.summary?.degradedModels ?? 0}
            {@const issues = (status?.summary?.cooldownModels ?? 0) + degraded}
            <span
              class={`text-2xl font-bold ${
                issues === 0 ? "text-emerald-400" : degraded > 0 ? "text-red-400" : "text-amber-400"
              }`}
            >
              {formatNumber(issues)}
            </span>
            <span class="text-xs text-white/45">{issues === 0 ? "all clear" : "active locks"}</span>
          {/if}
        </div>
      </div>
    </div>

    <!-- Live Model Preview Board -->
    <div class="rounded-xl border border-[#3a3a3a] bg-[#262626] overflow-hidden">
      <!-- Toolbar -->
      <div class="flex flex-col gap-3 border-b border-[#3a3a3a] p-4 lg:flex-row lg:items-center lg:justify-between">
        <div class="relative flex-1 lg:max-w-sm">
          <span
            aria-hidden="true"
            class="material-symbols-outlined pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-[18px] text-white/45"
          >
            search
          </span>
          <input
            bind:value={search}
            type="search"
            aria-label="Search live models"
            placeholder="Search models or providers…"
            class="w-full h-9 pl-9 pr-3 rounded-lg border border-[#3a3a3a] bg-[#1a1a1a] text-sm text-white placeholder-white/40 focus:outline-none focus:border-[#e56a4a]"
          />
        </div>

        <div class="flex flex-wrap items-center gap-1.5">
          {#each [
            { id: "all", label: "All" },
            { id: "operational", label: "Operational" },
            { id: "cooldown", label: "Cooldown" },
            { id: "combo", label: "Combos" },
          ] as opt (opt.id)}
            <button
              type="button"
              aria-pressed={statusFilter === opt.id}
              onclick={() => (statusFilter = opt.id)}
              class={`h-8 px-3 rounded-lg text-xs font-medium transition-colors border ${
                statusFilter === opt.id
                  ? "border-[#e56a4a]/60 bg-[#e56a4a]/15 text-[#ff9b7f]"
                  : "border-[#3a3a3a] bg-[#1a1a1a] text-white/65 hover:text-white"
              }`}
            >
              {opt.label}
            </button>
          {/each}

          {#if status?.providers?.length > 0}
            <span aria-hidden="true" class="hidden sm:inline-block h-4 w-px bg-[#3a3a3a] mx-1"></span>
            {#each status.providers.slice(0, 6) as prov (prov.id)}
              {@const active = selectedProvider === prov.id}
              <button
                type="button"
                aria-pressed={active}
                onclick={() => (selectedProvider = active ? "all" : prov.id)}
                class={`inline-flex items-center gap-1.5 h-8 px-2.5 rounded-lg text-xs font-medium transition-colors border ${
                  active
                    ? "border-[#e56a4a]/60 bg-[#e56a4a]/15 text-[#ff9b7f]"
                    : "border-[#3a3a3a] bg-[#1a1a1a] text-white/70 hover:text-white"
                }`}
              >
                <span aria-hidden="true" class={`size-1.5 rounded-full ${dotColorClass(prov.status)}`}></span>
                <span>{prov.name}</span>
              </button>
            {/each}
          {/if}
        </div>
      </div>

      {#if loading}
        <div class="divide-y divide-[#3a3a3a]" aria-busy="true">
          {#each [1, 2, 3, 4, 5] as idx (idx)}
            <div class="flex items-center justify-between gap-4 px-4 py-3.5">
              <div class="h-4 w-56 rounded bg-white/10 animate-pulse"></div>
              <div class="hidden sm:block h-4 w-24 rounded bg-white/10 animate-pulse"></div>
              <div class="h-5 w-20 rounded-full bg-white/10 animate-pulse"></div>
            </div>
          {/each}
        </div>
      {:else if previewModels.length === 0}
        <div class="px-6 py-12 text-center">
          <p class="text-sm font-medium text-white">No matching models</p>
          <p class="mt-1 text-xs text-white/55">Try clearing your search or status filter.</p>
          <button
            type="button"
            onclick={() => {
              search = "";
              selectedProvider = "all";
              statusFilter = "all";
            }}
            class="mt-4 h-8 px-3.5 rounded-lg border border-[#3a3a3a] bg-[#1a1a1a] text-xs font-semibold text-white hover:bg-[#303030] transition-colors"
          >
            Reset filters
          </button>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-sm">
            <thead>
              <tr class="border-b border-[#3a3a3a] bg-[#1f1f1f] text-[11px] font-semibold tracking-wide text-white/50 uppercase">
                <th class="px-4 py-2.5">Model ID</th>
                <th class="hidden px-3 py-2.5 sm:table-cell">Provider</th>
                <th class="hidden px-3 py-2.5 md:table-cell">Context</th>
                <th class="px-3 py-2.5 text-right">Status</th>
                <th class="w-12 px-3 py-2.5 text-right"><span class="sr-only">Copy</span></th>
              </tr>
            </thead>
            <tbody class="divide-y divide-[#3a3a3a]">
              {#each previewModels as model (model.id)}
                {@const meta = getModelStatusMeta(model.status)}
                {@const rem = model.status === "cooldown" ? getLiveRemainingMs(model, nowTick) : null}
                <tr class="hover:bg-white/[0.03] transition-colors">
                  <td class="px-4 py-3">
                    <div class="flex items-center gap-2.5 min-w-0">
                      {#if model.isCombo}
                        <span class="inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-purple-500/20 text-purple-300">
                          <span aria-hidden="true" class="material-symbols-outlined text-[14px]">layers</span>
                        </span>
                      {:else}
                        <span class="inline-flex size-6 shrink-0 items-center justify-center rounded-md bg-white/95 p-0.5">
                          <ProviderIcon
                            src={model.icon || model.providerIcon}
                            providerId={model.icon ? undefined : model.provider}
                            alt=""
                            size={16}
                            class="object-contain max-w-[16px] max-h-[16px]"
                            fallbackText={(model.providerName || "?").slice(0, 2).toUpperCase()}
                          />
                        </span>
                      {/if}
                      <span class="font-mono text-[13px] font-medium text-white truncate">{model.id}</span>
                    </div>
                  </td>
                  <td class="hidden px-3 py-3 text-xs text-white/70 sm:table-cell">
                    {model.providerName}
                  </td>
                  <td class="hidden px-3 py-3 font-mono text-xs text-white/60 tabular-nums md:table-cell">
                    {formatContext(model.contextLength)}
                  </td>
                  <td class="px-3 py-3 text-right whitespace-nowrap">
                    <div class="inline-flex flex-col items-end gap-0.5">
                      <span
                        class={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-semibold ${statusPillClasses(model.status)}`}
                      >
                        <span aria-hidden="true" class={`size-1.5 rounded-full ${dotColorClass(model.status)}`}></span>
                        <span>{meta.label}</span>
                      </span>
                      {#if rem !== null && rem > 0}
                        <span class="font-mono text-[10px] text-amber-300 tabular-nums">
                          {formatRemaining(rem)} left
                        </span>
                      {/if}
                    </div>
                  </td>
                  <td class="px-3 py-3 text-right">
                    <button
                      type="button"
                      title="Copy model ID"
                      aria-label={`Copy ${model.id}`}
                      onclick={() => clip.copy(model.id, model.id)}
                      class="inline-flex size-7 items-center justify-center rounded-md text-white/55 hover:text-white hover:bg-white/10 transition-colors"
                    >
                      <span aria-hidden="true" class="material-symbols-outlined text-[15px]">
                        {clip.copied === model.id ? "check" : "content_copy"}
                      </span>
                    </button>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}

      <!-- Bottom bar -->
      <div class="flex flex-wrap items-center justify-between gap-3 border-t border-[#3a3a3a] bg-[#1f1f1f] px-4 py-3 text-xs text-white/60">
        <span class="tabular-nums">
          Showing <strong class="text-white">{formatNumber(previewModels.length)}</strong> of
          <strong class="text-white">{formatNumber(filteredModels.length)}</strong> matching models
        </span>
        <a
          href="/status"
          class="inline-flex items-center gap-1 font-semibold text-[#e56a4a] hover:text-[#ff8a6b] transition-colors"
        >
          <span>Inspect all models, SDK snippets &amp; live ping</span>
          <span aria-hidden="true" class="material-symbols-outlined text-[15px]">arrow_forward</span>
        </a>
      </div>
    </div>
  </div>
</section>
