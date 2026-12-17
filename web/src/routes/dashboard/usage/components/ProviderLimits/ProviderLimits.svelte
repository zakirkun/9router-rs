<script>
  import { untrack } from "svelte";
  import { page as pageState } from "$app/state";
  import { goto } from "$app/navigation";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import QuotaTable from "./QuotaTable.svelte";
  import Toggle from "$lib/shared/components/Toggle.svelte";
  import Tooltip from "$lib/shared/components/Tooltip.svelte";
  import { useDialogBehavior } from "$lib/shared/components/useDialogBehavior.svelte.js";
  import {
    parseQuotaData,
    filterQuotasByVisibility,
    getHiddenQuotaRows,
    getQuotaVisibilityKey,
    getConnectionLabel,
    getEarliestQuotaResetTime,
    getQuotaAvailability,
    sortVisibleConnections,
    buildLoadingState,
    filterQuotaStateByConnections,
    getConnectionsEmptyMessage,
    getConnectionsPaginationSummary,
    getSafePagination,
    getSafeTotals,
    shouldResetPage,
    getPaginationPageValue,
    getProviderOptions,
    reconcileConnectionsPage,
    getQuotaCache,
    setQuotaCache,
    QUOTA_CACHE_KEY,
    REFRESH_INTERVAL_MS,
    CLAUDE_REFRESH_INTERVAL_MS,
    AUTO_REFRESH_STORAGE_KEY,
    CONNECTIONS_PAGE_SIZE,
    ACCOUNT_PAGE_SIZE_OPTIONS,
    ACCOUNT_PAGE_SIZE_MAX,
    ACCOUNT_FILTER_OPTIONS,
    QUOTA_SORT_OPTIONS,
  } from "./utils";
  import Card from "$lib/shared/components/Card.svelte";
  import Button from "$lib/shared/components/Button.svelte";
  import { ConfirmModal, EditConnectionModal } from "$lib/shared/components";
  import AutoPingScheduleModal from "../../../providers/[id]/AutoPingScheduleModal.svelte";
  import UsageCredentialModal from "./UsageCredentialModal.svelte";
  import RefreshCountdown from "./RefreshCountdown.svelte";
  import { getScheduleSlotLabels } from "$lib/shared/services/quotaPingSchedule";
  import { USAGE_SUPPORTED_PROVIDERS, AI_PROVIDERS } from "$lib/shared/constants/providers";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  const KIRO_METHOD_LABELS = {
    "builder-id": "AWS Builder ID",
    idc: "IAM Identity Center",
    google: "Google",
    github: "GitHub",
    imported: "Imported Token",
    api_key: "API Key",
  };

  const AUTO_PING_SETTINGS_KEYS = {
    claude: "claudeAutoPing",
    codex: "codexAutoPing",
  };

  const CLAUDE_RESET_LIMIT_NAMES = {
    five_hour: "session",
    seven_day: "weekly",
    seven_day_overage_included: "weekly",
    seven_day_opus: "Opus weekly",
    seven_day_sonnet: "Sonnet weekly",
  };

  function kiroMethodLabel(conn) {
    const m = conn.providerSpecificData?.authMethod;
    if (m && KIRO_METHOD_LABELS[m]) return KIRO_METHOD_LABELS[m];
    return conn.authType === "api_key" ? "API Key" : "OAuth";
  }

  function getConnectionSecondaryLabel(connection) {
    if (connection.name?.trim() && connection.email?.trim() && connection.name.trim() !== connection.email.trim()) {
      return connection.email.trim();
    }
    if (
      connection.name?.trim() &&
      connection.displayName?.trim() &&
      connection.name.trim() !== connection.displayName.trim()
    ) {
      return connection.displayName.trim();
    }
    return null;
  }

  function kiroRegion(conn) {
    const r = conn.providerSpecificData?.region;
    if (r) return r;
    const arn = conn.providerSpecificData?.profileArn;
    const seg = typeof arn === "string" ? arn.split(":")[3] : "";
    return seg || "";
  }

  function getCodexResetCreditCount(quota) {
    const value = quota?.raw?.resetCredits?.availableCount;
    const count = typeof value === "number" ? value : Number(value);
    return Number.isFinite(count) ? Math.max(0, count) : 0;
  }

  function formatClaudeResetClears(clears) {
    const names = [...new Set((clears || []).map((c) => CLAUDE_RESET_LIMIT_NAMES[c]).filter(Boolean))];
    return names.length ? `${names.join(" + ")} limits` : "limits";
  }

  function claudeGrantStatus(grant) {
    if (grant.resetsLeft <= 0) return "used";
    if (grant.paused) return "paused";
    if (grant.endsAt && new Date(grant.endsAt).getTime() <= Date.now()) return "expired";
    if (grant.usableNow) return "usable now";
    if (grant.startsAt && new Date(grant.startsAt).getTime() > Date.now()) return "not started";
    return grant.useRequiresLimit ? "at limit only" : "unavailable";
  }

  function providerLabel(providerId) {
    return AI_PROVIDERS[providerId]?.name || providerId;
  }

  function formatCreditDate(value) {
    if (!value) return "N/A";
    const date = new Date(value);
    if (!Number.isFinite(date.getTime())) return "N/A";
    return date.toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      year: "numeric",
      hour: "numeric",
      minute: "2-digit",
    });
  }

  function formatTimeRemaining(value) {
    if (!value) return "N/A";
    const diffMs = new Date(value).getTime() - Date.now();
    if (!Number.isFinite(diffMs)) return "N/A";
    if (diffMs <= 0) return "Expired";
    const totalHours = Math.ceil(diffMs / (60 * 60 * 1000));
    const days = Math.floor(totalHours / 24);
    const hours = totalHours % 24;
    return days > 0 ? `${days}d ${hours}h` : `${hours}h`;
  }

  const clip = useCopyToClipboard();

  let connections = $state([]);
  let quotaData = $state({});
  let loading = $state({});
  let errors = $state({});
  let autoRefresh = $state(true);
  let autoPingConfigs = $state({ claude: {}, codex: {} });
  let scheduleConnection = $state(null);
  let lastUpdated = $state(null);
  let hasHydratedAutoRefresh = $state(false);
  let refreshingAll = $state(false);
  let connectionsLoading = $state(true);
  let deletingId = $state(null);
  let togglingId = $state(null);
  let resettingLimitId = $state(null);
  let resetConfirmState = $state(null);
  let resetCreditsState = $state(null);
  let resetCreditsPanelEl = $state(null);

  useDialogBehavior(() => ({
    isOpen: Boolean(resetCreditsState),
    onClose: () => (resetCreditsState = null),
    panel: resetCreditsPanelEl,
  }));

  let showEditModal = $state(false);
  let selectedConnection = $state(null);
  let usageCredentialConnection = $state(null);
  let proxyPools = $state([]);
  let providerFilter = $state(pageState.url.searchParams.get("provider") || "all");
  let providerOptions = $state([]);
  let accountFilter = $state("all");
  let quotaSortMode = $state("default");
  let quotaVisibility = $state({});
  let expiringFirst = $state(false);
  let providerMenuOpen = $state(false);
  let bulkToggling = $state(false);
  let currentPage = $state(1);
  let pageSize = $state(CONNECTIONS_PAGE_SIZE);
  let customPageSizeInput = $state(String(CONNECTIONS_PAGE_SIZE));
  let pagination = $state({
    page: 1,
    pageSize: CONNECTIONS_PAGE_SIZE,
    total: 0,
    totalPages: 1,
  });
  let totals = $state({
    eligibleConnections: 0,
    providerFilteredConnections: 0,
  });

  let intervalId = null;
  let tickCount = 0;

  function setProviderFilter(value) {
    providerFilter = value;
    try {
      const params = new URLSearchParams(pageState.url.searchParams.toString());
      if (value === "all") params.delete("provider");
      else params.set("provider", value);
      const pathname = pageState.url.pathname;
      const newUrl = params.toString() ? `${pathname}?${params.toString()}` : pathname;
      goto(newUrl, { replaceState: true, noScroll: true, keepFocus: true });
    } catch {
      /* non-fatal */
    }
  }

  async function fetchConnections(targetPage = currentPage) {
    try {
      const params = new URLSearchParams({
        page: String(targetPage),
        pageSize: String(pageSize),
        accountStatus: accountFilter,
        sort: "priority",
      });

      if (providerFilter !== "all") {
        params.set("provider", providerFilter);
      }

      const response = await fetch(`/api/providers/client?${params.toString()}`);
      if (!response.ok) throw new Error("Failed to fetch connections");

      const data = await response.json();
      const connectionList = data.connections || [];
      const nextPagination = getSafePagination(data.pagination, pageSize);
      const nextTotals = getSafeTotals(data.totals, connectionList.length);

      connections = connectionList;
      providerOptions = getProviderOptions(data.providerOptions);
      pagination = nextPagination;
      totals = nextTotals;
      currentPage = getPaginationPageValue(data.pagination, targetPage);
      return connectionList;
    } catch (error) {
      console.error("Error fetching connections:", error);
      connections = [];
      providerOptions = [];
      pagination = { page: 1, pageSize, total: 0, totalPages: 1 };
      totals = { eligibleConnections: 0, providerFilteredConnections: 0 };
      return [];
    }
  }

  async function fetchQuota(connectionId, provider, { force = false } = {}) {
    loading = { ...loading, [connectionId]: true };
    errors = { ...errors, [connectionId]: null };

    try {
      const url = `/api/usage/${connectionId}${force ? "?force=1" : ""}`;
      const response = await fetch(url);

      if (!response.ok) {
        const errorData = await response.json().catch(() => ({}));
        const errorMsg = errorData.error || response.statusText;

        if (response.status === 404) {
          return;
        }

        if (response.status === 401) {
          const quotaEntry = { quotas: [], message: errorMsg };
          quotaData = { ...quotaData, [connectionId]: quotaEntry };
          setQuotaCache(connectionId, quotaEntry);
          return;
        }

        throw new Error(`HTTP ${response.status}: ${errorMsg}`);
      }

      const data = await response.json();
      const parsedQuotas = parseQuotaData(provider, data);

      const quotaEntry = {
        quotas: parsedQuotas,
        plan: data.plan || null,
        message: data.message || null,
        raw: data,
      };

      quotaData = { ...quotaData, [connectionId]: quotaEntry };
      setQuotaCache(connectionId, quotaEntry);
    } catch (error) {
      console.error(`[ProviderLimits] Error fetching quota for ${provider} (${connectionId}):`, error);
      errors = { ...errors, [connectionId]: error.message || "Failed to fetch quota" };
    } finally {
      loading = { ...loading, [connectionId]: false };
    }
  }

  async function refreshProvider(connectionId, provider) {
    await fetchQuota(connectionId, provider, { force: true });
    lastUpdated = new Date();
  }

  async function handleResetCodexLimit(connectionId, provider) {
    if ((provider !== "codex" && provider !== "claude") || resettingLimitId) return;

    resettingLimitId = connectionId;
    errors = { ...errors, [connectionId]: null };

    try {
      const response =
        provider === "claude"
          ? await fetch(`/api/usage/${connectionId}/claude-reset`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ grantId: quotaData[connectionId]?.raw?.resetCredits?.nextGrantId }),
            })
          : await fetch(`/api/usage/${connectionId}/codex-reset-credits`, { method: "POST" });
      const result = await response.json().catch(() => ({}));

      if (!response.ok) {
        throw new Error(result.message || result.error || result.code || "Failed to reset limit");
      }

      await fetchQuota(connectionId, provider, { force: true });
      lastUpdated = new Date();
    } catch (error) {
      errors = { ...errors, [connectionId]: error.message || "Failed to reset limit" };
    } finally {
      resettingLimitId = null;
    }
  }

  function handleViewClaudeResets(connection, resetCredits) {
    resetCreditsState = { connection, loading: false, error: null, data: { kind: "claude", ...resetCredits } };
  }

  async function handleViewCodexResetCredits(connection) {
    resetCreditsState = { connection, loading: true, error: null, data: null };
    try {
      const response = await fetch(`/api/usage/${connection.id}/codex-reset-credits`, { cache: "no-store" });
      const result = await response.json().catch(() => ({}));
      if (!response.ok) {
        throw new Error(result.error || result.message || "Failed to load Codex reset credits");
      }
      const credits = Array.isArray(result.credits) ? [...result.credits] : [];
      credits.sort((a, b) => {
        const aTime = a.expiresAt ? new Date(a.expiresAt).getTime() : Number.POSITIVE_INFINITY;
        const bTime = b.expiresAt ? new Date(b.expiresAt).getTime() : Number.POSITIVE_INFINITY;
        return aTime - bTime;
      });
      resetCreditsState = { connection, loading: false, error: null, data: { ...result, credits } };
    } catch (error) {
      resetCreditsState = {
        connection,
        loading: false,
        error: error.message || "Failed to load Codex reset credits",
        data: null,
      };
    }
  }

  async function handleDeleteConnection(id) {
    if (!confirm("Delete this connection?")) return;
    deletingId = id;
    try {
      const res = await fetch(`/api/providers/${id}`, { method: "DELETE" });
      if (res.ok) {
        const nextQ = { ...quotaData };
        delete nextQ[id];
        quotaData = nextQ;
        const nextL = { ...loading };
        delete nextL[id];
        loading = nextL;
        const nextE = { ...errors };
        delete nextE[id];
        errors = nextE;

        if (typeof window !== "undefined") {
          try {
            const cache = getQuotaCache();
            if (cache[id]) {
              delete cache[id];
              window.localStorage.setItem(QUOTA_CACHE_KEY, JSON.stringify(cache));
            }
          } catch (e) {
            console.error("Error deleting cache entry:", e);
          }
        }

        await reconcileConnectionsPage(fetchConnections, currentPage);
      }
    } catch (error) {
      console.error("Error deleting connection:", error);
    } finally {
      deletingId = null;
    }
  }

  async function handleToggleConnectionActive(id, isActive) {
    togglingId = id;
    try {
      const res = await fetch(`/api/providers/${id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ isActive }),
      });
      if (res.ok) {
        await reconcileConnectionsPage(fetchConnections, currentPage);
      }
    } catch (error) {
      console.error("Error updating connection status:", error);
    } finally {
      togglingId = null;
    }
  }

  async function handleUpdateConnection(formData) {
    if (!selectedConnection?.id) return;
    const connectionId = selectedConnection.id;
    const provider = selectedConnection.provider;
    try {
      const res = await fetch(`/api/providers/${connectionId}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(formData),
      });
      if (res.ok) {
        await fetchConnections();
        showEditModal = false;
        selectedConnection = null;
        if (USAGE_SUPPORTED_PROVIDERS.includes(provider)) {
          await fetchQuota(connectionId, provider);
        }
      }
    } catch (error) {
      console.error("Error saving connection:", error);
    }
  }

  async function refreshAll(force = false) {
    if (refreshingAll) return;
    refreshingAll = true;

    const tick = (tickCount += 1);
    const claudeEvery = Math.round(CLAUDE_REFRESH_INTERVAL_MS / REFRESH_INTERVAL_MS);
    const shouldFetch = (conn) => force || conn.provider !== "claude" || tick % claudeEvery === 0;

    try {
      const visibleConnections = await fetchConnections(currentPage);
      loading = buildLoadingState(visibleConnections);
      errors = filterQuotaStateByConnections(errors, visibleConnections);
      quotaData = filterQuotaStateByConnections(quotaData, visibleConnections);

      await Promise.all(
        visibleConnections.filter(shouldFetch).map((conn) => fetchQuota(conn.id, conn.provider))
      );

      lastUpdated = new Date();
    } catch (error) {
      console.error("Error refreshing all providers:", error);
    } finally {
      refreshingAll = false;
    }
  }

  // Initial proxy pools & settings
  $effect(() => {
    let cancelled = false;
    untrack(() => {
      fetch("/api/proxy-pools?isActive=true", { cache: "no-store" })
        .then((res) => res.json())
        .then((data) => {
          if (!cancelled && data?.proxyPools) proxyPools = data.proxyPools;
        })
        .catch(() => {});

      fetch("/api/settings", { cache: "no-store" })
        .then((r) => (r.ok ? r.json() : {}))
        .then((s) => {
          if (cancelled) return;
          autoPingConfigs = {
            claude: s?.claudeAutoPing || {},
            codex: s?.codexAutoPing || {},
          };
          quotaVisibility = s?.quotaVisibility || {};
        })
        .catch(() => {});

      if (typeof window !== "undefined") {
        const stored = window.localStorage.getItem(AUTO_REFRESH_STORAGE_KEY);
        autoRefresh = stored === null ? true : stored === "true";
        hasHydratedAutoRefresh = true;
      }
    });
    return () => {
      cancelled = true;
    };
  });

  // Fetch connections & quotas whenever filters/page change
  $effect(() => {
    const p = currentPage;
    void pageSize;
    void accountFilter;
    void providerFilter;
    void expiringFirst;

    untrack(() => {
      const run = async () => {
        connectionsLoading = true;
        const visibleConnections = await fetchConnections(p);
        connectionsLoading = false;

        loading = buildLoadingState(visibleConnections);
        errors = filterQuotaStateByConnections(errors, visibleConnections);
        quotaData = filterQuotaStateByConnections(quotaData, visibleConnections);

        await Promise.all(visibleConnections.map((conn) => fetchQuota(conn.id, conn.provider)));
        lastUpdated = new Date();
      };
      run();
    });
  });

  // Persist auto-refresh
  $effect(() => {
    if (typeof window === "undefined" || !hasHydratedAutoRefresh) return;
    window.localStorage.setItem(AUTO_REFRESH_STORAGE_KEY, String(autoRefresh));
  });

  // Auto-refresh interval + Page Visibility API
  $effect(() => {
    if (!hasHydratedAutoRefresh || !autoRefresh) {
      if (intervalId) {
        clearInterval(intervalId);
        intervalId = null;
      }
      return;
    }

    const start = () => {
      if (!intervalId) intervalId = setInterval(() => refreshAll(), REFRESH_INTERVAL_MS);
    };
    const stop = () => {
      if (intervalId) {
        clearInterval(intervalId);
        intervalId = null;
      }
    };
    const onVisibilityChange = () => {
      if (document.hidden) stop();
      else start();
    };

    if (!document.hidden) start();
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  });

  async function handleSaveAutoPing(connectionId, provider, { reactive, schedule }) {
    const settingsKey = AUTO_PING_SETTINGS_KEYS[provider];
    if (!settingsKey) return;

    const previous = autoPingConfigs;
    const prevCfg = autoPingConfigs[provider] || {};
    const nextProviderCfg = {
      ...prevCfg,
      connections: { ...(prevCfg.connections || {}), [connectionId]: reactive },
      schedules: { ...(prevCfg.schedules || {}), [connectionId]: schedule },
    };
    autoPingConfigs = { ...autoPingConfigs, [provider]: nextProviderCfg };

    try {
      const r = await fetch("/api/settings", { cache: "no-store" });
      const s = r.ok ? await r.json() : {};
      const fullCfg = {
        ...(s[settingsKey] || {}),
        connections: nextProviderCfg.connections,
        schedules: nextProviderCfg.schedules,
      };
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ [settingsKey]: fullCfg }),
      });
    } catch {
      autoPingConfigs = previous;
    }
  }

  async function updateQuotaVisibility(nextVisibility, previousVisibility) {
    quotaVisibility = nextVisibility;
    try {
      const response = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ quotaVisibility: nextVisibility }),
      });
      if (!response.ok) throw new Error("Failed to update quota visibility");
    } catch (error) {
      console.error("Error updating quota visibility:", error);
      quotaVisibility = previousVisibility;
    }
  }

  function handleHideQuota(provider, quota) {
    const key = getQuotaVisibilityKey(quota);
    if (!provider || !key) return;

    const previous = quotaVisibility;
    const providerVisibility = previous[provider] || {};
    const hidden = new Set(providerVisibility.hidden || []);
    hidden.add(key);
    if (provider === "antigravity") {
      if (key === "gemini") {
        for (const k of hidden) {
          if (k.startsWith("gemini-") && !k.includes("image")) hidden.delete(k);
        }
      } else if (key === "claude") {
        for (const k of hidden) {
          if (k.startsWith("claude-")) hidden.delete(k);
        }
      }
    }
    const next = {
      ...previous,
      [provider]: {
        ...providerVisibility,
        hidden: [...hidden],
      },
    };
    updateQuotaVisibility(next, previous);
  }

  function handleShowQuota(provider, quota) {
    const key = getQuotaVisibilityKey(quota);
    if (!provider || !key) return;

    const previous = quotaVisibility;
    const providerVisibility = previous[provider] || {};
    const hidden = new Set(providerVisibility.hidden || []);
    hidden.delete(key);
    if (provider === "antigravity") {
      if (key === "gemini") {
        for (const k of hidden) {
          if (k.startsWith("gemini-") && !k.includes("image")) hidden.delete(k);
        }
      } else if (key === "claude") {
        for (const k of hidden) {
          if (k.startsWith("claude-")) hidden.delete(k);
        }
      }
    }
    const next = {
      ...previous,
      [provider]: {
        ...providerVisibility,
        hidden: [...hidden],
      },
    };
    updateQuotaVisibility(next, previous);
  }

  async function bulkSetActive(targetIds, isActive) {
    if (!targetIds.length || bulkToggling) return;
    bulkToggling = true;
    try {
      await Promise.all(
        targetIds.map((id) =>
          fetch(`/api/providers/${id}`, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ isActive }),
          })
        )
      );
      await reconcileConnectionsPage(fetchConnections, currentPage);
    } catch (error) {
      console.error("Error bulk toggling connections:", error);
    } finally {
      bulkToggling = false;
    }
  }

  let sortedConnections = $derived(
    sortVisibleConnections(connections, quotaData, expiringFirst, providerFilter, quotaSortMode)
  );
  let depletedIds = $derived(
    sortedConnections
      .filter((conn) => conn.isActive !== false && getQuotaAvailability(quotaData[conn.id]?.quotas) === "depleted")
      .map((conn) => conn.id)
  );
  let availableIds = $derived(
    sortedConnections
      .filter((conn) => conn.isActive === false && getQuotaAvailability(quotaData[conn.id]?.quotas) === "available")
      .map((conn) => conn.id)
  );
  let hasQuotaReset = $derived(
    sortedConnections.some((conn) => Number.isFinite(getEarliestQuotaResetTime(quotaData[conn.id]?.quotas)))
  );
  let selectedProviderLabel = $derived(
    providerFilter === "all" ? "All providers" : providerLabel(providerFilter)
  );
  let hasEligibleConnections = $derived(totals.eligibleConnections > 0);
  let hasVisibleConnections = $derived(sortedConnections.length > 0);
  let emptyState = $derived(getConnectionsEmptyMessage(totals, providerFilter, accountFilter));
  let connectionsPageSummary = $derived(getConnectionsPaginationSummary(pagination));
  let isCustomPageSize = $derived(!ACCOUNT_PAGE_SIZE_OPTIONS.includes(pageSize));
</script>

{#if !connectionsLoading && !hasEligibleConnections}
  <Card padding="lg">
    <div class="text-center py-12">
      <span class="material-symbols-outlined text-[64px] text-text-muted opacity-20">
        cloud_off
      </span>
      <h3 class="mt-4 text-lg font-semibold text-text-primary">
        No Providers Connected
      </h3>
      <p class="mt-2 text-sm text-text-muted max-w-md mx-auto">
        Connect to providers with OAuth to track your API quota limits and usage.
      </p>
    </div>
  </Card>
{:else if !connectionsLoading && !hasVisibleConnections}
  <Card padding="lg">
    <div class="text-center py-12">
      <span class="material-symbols-outlined text-[64px] text-text-muted opacity-20">
        {emptyState.icon}
      </span>
      <h3 class="mt-4 text-lg font-semibold text-text-primary">
        {emptyState.title}
      </h3>
      <p class="mt-2 text-sm text-text-muted max-w-md mx-auto">
        {emptyState.description}
      </p>
    </div>
  </Card>
{:else}
  <div class="space-y-6">
    <!-- Header Controls -->
    <div class="flex flex-col gap-4 sm:flex-row sm:items-center sm:justify-end">
      <div class="flex flex-wrap items-center gap-1.5">
        <div class="relative">
          <button
            type="button"
            onclick={() => (providerMenuOpen = !providerMenuOpen)}
            class="flex h-9 items-center justify-between gap-1.5 rounded-full px-3 text-xs text-text-primary lg-inset transition-colors hover:bg-black/5 dark:hover:bg-white/10"
            aria-haspopup="menu"
            aria-expanded={providerMenuOpen}
            title="Filter quota providers"
          >
            <span class="flex min-w-0 items-center gap-1.5">
              {#if providerFilter === "all"}
                <span class="material-symbols-outlined text-text-muted" style="font-size: 16px;">apps</span>
              {:else}
                <ProviderIcon
                  src={`/providers/${providerFilter}.png`}
                  alt={providerFilter}
                  size={18}
                  className="size-[18px] rounded object-contain"
                  fallbackText={providerFilter.slice(0, 2).toUpperCase()}
                />
              {/if}
              <span class="truncate hidden lg:inline">{selectedProviderLabel}</span>
            </span>
            <span class="material-symbols-outlined text-text-muted" style="font-size: 12px;">expand_more</span>
          </button>

          {#if providerMenuOpen}
            <button
              type="button"
              class="fixed inset-0 z-30 bg-transparent"
              aria-label="Close provider filter"
              onclick={() => (providerMenuOpen = false)}
            ></button>
            <div class="absolute left-0 z-40 mt-2 w-64 overflow-hidden rounded-[16px] lg-menu lg-materialize p-1.5 sm:w-72">
              <button
                type="button"
                onclick={() => {
                  if (shouldResetPage(providerFilter, "all")) currentPage = 1;
                  setProviderFilter("all");
                  providerMenuOpen = false;
                }}
                class={`flex w-full items-center gap-3 rounded-xl px-3 py-2.5 text-left text-sm transition-colors ${providerFilter === "all" ? "bg-primary/10 text-primary" : "text-text-primary hover:bg-black/5 dark:hover:bg-white/10"}`}
              >
                <span class="material-symbols-outlined text-[22px]">apps</span>
                <span class="font-medium">All providers</span>
                {#if providerFilter === "all"}
                  <span class="material-symbols-outlined ml-auto text-[20px]">check</span>
                {/if}
              </button>
              <div class="my-1 h-px bg-black/10 dark:bg-white/10"></div>
              <div class="max-h-72 overflow-y-auto pr-1">
                {#each providerOptions as provider (provider)}
                  <button
                    type="button"
                    onclick={() => {
                      if (shouldResetPage(providerFilter, provider)) currentPage = 1;
                      setProviderFilter(provider);
                      providerMenuOpen = false;
                    }}
                    class={`flex w-full items-center gap-3 rounded-xl px-3 py-2.5 text-left text-sm transition-colors ${providerFilter === provider ? "bg-primary/10 text-primary" : "text-text-primary hover:bg-black/5 dark:hover:bg-white/10"}`}
                  >
                    <ProviderIcon
                      src={`/providers/${provider}.png`}
                      alt={provider}
                      size={24}
                      className="size-6 rounded-md object-contain"
                      fallbackText={provider.slice(0, 2).toUpperCase()}
                    />
                    <span class="font-medium">{providerLabel(provider)}</span>
                    {#if providerFilter === provider}
                      <span class="material-symbols-outlined ml-auto text-[20px]">check</span>
                    {/if}
                  </button>
                {/each}
              </div>
            </div>
          {/if}
        </div>

        <div class="relative">
          <span class="material-symbols-outlined pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-text-muted" style="font-size: 16px;">
            account_circle
          </span>
          <select
            value={accountFilter}
            onchange={(event) => {
              const nextValue = event.currentTarget.value;
              if (shouldResetPage(accountFilter, nextValue)) currentPage = 1;
              accountFilter = nextValue;
            }}
            class="h-9 rounded-full pl-9 text-xs text-text-primary lg-inset outline-none transition-colors hover:bg-black/5 dark:hover:bg-white/10"
            aria-label="Filter accounts by status"
          >
            {#each ACCOUNT_FILTER_OPTIONS as option (option.value)}
              <option value={option.value}>{option.label}</option>
            {/each}
          </select>
        </div>

        {#if providerFilter === "codex"}
          <select
            value={quotaSortMode}
            onchange={(event) => (quotaSortMode = event.currentTarget.value)}
            class="h-9 rounded-full px-3 text-xs text-text-primary lg-inset outline-none transition-colors hover:bg-black/5 dark:hover:bg-white/10"
            aria-label="Sort Codex quotas by remaining"
          >
            {#each QUOTA_SORT_OPTIONS as option (option.value)}
              <option value={option.value}>{option.label}</option>
            {/each}
          </select>
        {/if}

        <button
          type="button"
          onclick={() => (expiringFirst = !expiringFirst)}
          disabled={!expiringFirst && !hasQuotaReset}
          aria-pressed={expiringFirst}
          class={`flex h-9 shrink-0 items-center gap-1.5 rounded-full px-3 text-xs transition-colors ${expiringFirst ? "border border-amber-500/40 bg-amber-500/10 text-amber-600 dark:text-amber-400" : "text-text-muted lg-inset hover:text-text-primary"}`}
          title="Sort accounts by earliest quota reset time"
        >
          <span class="material-symbols-outlined" style="font-size: 16px;">hourglass_top</span>
          <span class="hidden sm:inline">Expiring first</span>
        </button>

        <button
          type="button"
          onclick={() => bulkSetActive(depletedIds, false)}
          disabled={bulkToggling || !depletedIds.length}
          class="flex h-9 shrink-0 items-center gap-1.5 rounded-full px-3 text-xs text-red-500 lg-inset transition-colors disabled:opacity-50"
          title="Disable connections with depleted quota on the current page"
        >
          <span class="material-symbols-outlined" style="font-size: 16px;">block</span>
          <span class="hidden sm:inline">Turn off Empty</span>
        </button>

        <button
          type="button"
          onclick={() => bulkSetActive(availableIds, true)}
          disabled={bulkToggling || !availableIds.length}
          class="flex h-9 shrink-0 items-center gap-1.5 rounded-full px-3 text-xs text-emerald-500 lg-inset transition-colors disabled:opacity-50"
          title="Enable connections that still have quota on the current page"
        >
          <span class="material-symbols-outlined" style="font-size: 16px;">check_circle</span>
          <span class="hidden sm:inline">Turn on Available</span>
        </button>

        <button
          type="button"
          onclick={() => (autoRefresh = !autoRefresh)}
          class="flex h-9 shrink-0 items-center gap-1.5 rounded-full px-3 text-xs text-text-muted transition-colors hover:text-text-primary lg-inset"
          title={autoRefresh ? "Disable auto-refresh" : "Enable auto-refresh"}
        >
          <span
            class={`material-symbols-outlined ${autoRefresh ? "text-primary" : "text-text-muted"}`}
            style="font-size: 16px;"
          >
            {autoRefresh ? "toggle_on" : "toggle_off"}
          </span>
          <span class="hidden text-text-primary sm:inline">Auto-refresh</span>
          {#if autoRefresh}
            {#key lastUpdated?.getTime?.() ?? 0}
              <RefreshCountdown />
            {/key}
          {/if}
        </button>

        <button
          type="button"
          onclick={() => refreshAll(true)}
          disabled={refreshingAll}
          class="flex size-9 shrink-0 items-center justify-center rounded-full text-text-primary transition-colors hover:bg-black/5 lg-inset disabled:opacity-50 dark:hover:bg-white/5"
          title="Refresh all"
        >
          <span class={`material-symbols-outlined ${refreshingAll ? "animate-spin" : ""}`} style="font-size: 16px;">
            refresh
          </span>
        </button>
      </div>
    </div>

    {#if expiringFirst}
      <div class="rounded-xl border border-amber-500/20 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
        Expiring-first currently reorders accounts inside the current page.
        Cross-page ordering still follows backend pagination.
      </div>
    {/if}

    <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
      {#each sortedConnections as conn (conn.id)}
        {@const quota = quotaData[conn.id]}
        {@const isLoading = loading[conn.id]}
        {@const error = errors[conn.id]}
        {@const isInactive = conn.isActive === false}
        {@const isCodex = conn.provider === "codex"}
        {@const claudeReset = conn.provider === "claude" ? quota?.raw?.resetCredits : null}
        {@const resetLabel = isCodex ? "Codex reset credit" : "Claude limit reset"}
        {@const resetCreditCount = getCodexResetCreditCount(quota)}
        {@const isResettingLimit = resettingLimitId === conn.id}
        {@const rowBusy = deletingId === conn.id || togglingId === conn.id || isResettingLimit}
        {@const rawQuotas = quota?.quotas || []}
        {@const visibleQuotas = filterQuotasByVisibility(conn.provider, rawQuotas, quotaVisibility)}
        {@const hiddenQuotaRows = getHiddenQuotaRows(conn.provider, rawQuotas, quotaVisibility)}
        {@const usageCredential = AI_PROVIDERS?.[conn.provider]?.usageCredential}

        <Card padding="none" class={`min-w-0 ${isInactive ? "opacity-60" : ""}`}>
          <div class="px-3 py-2 border-b border-black/10 dark:border-white/10">
            <div class="flex items-center justify-between gap-2">
              <div class="flex items-center gap-2 min-w-0">
                <div class="w-8 h-8 shrink-0 rounded-md flex items-center justify-center overflow-hidden">
                  <ProviderIcon
                    src={`/providers/${conn.provider}.png`}
                    alt={conn.provider}
                    size={32}
                    className="object-contain"
                    fallbackText={conn.provider?.slice(0, 2).toUpperCase() || "PR"}
                  />
                </div>
                <div class="min-w-0">
                  <h3 class="text-sm font-semibold text-text-primary truncate">
                    {providerLabel(conn.provider)}
                  </h3>
                  {#if getConnectionLabel(conn)}
                    <p class="text-xs text-text-muted truncate">{getConnectionLabel(conn)}</p>
                  {/if}
                  {#if getConnectionSecondaryLabel(conn)}
                    <p class="text-[11px] text-text-muted/80 truncate">{getConnectionSecondaryLabel(conn)}</p>
                  {/if}
                  {#if conn.provider === "kiro"}
                    <div class="mt-1 flex flex-wrap items-center gap-1">
                      <span class="rounded-full bg-brand-500/10 px-2 py-0.5 text-[10px] font-semibold text-brand-600 dark:text-brand-300">
                        {kiroMethodLabel(conn)}
                      </span>
                      {#if kiroRegion(conn)}
                        <span class="rounded-full bg-blue-500/10 px-2 py-0.5 text-[10px] font-semibold text-blue-600 dark:text-blue-400">
                          {kiroRegion(conn)}
                        </span>
                      {/if}
                      <span
                        class={`rounded-full px-2 py-0.5 text-[10px] font-semibold ${
                          isInactive
                            ? "bg-surface-2 text-text-muted"
                            : conn.testStatus === "active" || conn.testStatus === "success"
                              ? "bg-green-500/10 text-green-700 dark:text-green-400"
                              : conn.testStatus === "error" || conn.testStatus === "expired" || conn.testStatus === "unavailable"
                                ? "bg-red-500/10 text-red-600 dark:text-red-400"
                                : "bg-surface-2 text-text-muted"
                        }`}
                      >
                        {isInactive ? "disabled" : conn.testStatus || "unknown"}
                      </span>
                      {#if conn.providerSpecificData?.profileArn}
                        <button
                          type="button"
                          onclick={() => clip.copy(conn.providerSpecificData.profileArn, conn.id)}
                          title={conn.providerSpecificData.profileArn}
                          class="inline-flex max-w-full items-center gap-1 rounded-full border border-border-subtle px-2 py-0.5 text-[10px] text-text-muted transition-colors hover:text-primary"
                        >
                          <span class="material-symbols-outlined text-[12px]">
                            {clip.copied === conn.id ? "check" : "content_copy"}
                          </span>
                          <code class="truncate font-mono">{conn.providerSpecificData.profileArn}</code>
                        </button>
                      {/if}
                    </div>
                  {/if}
                </div>
              </div>

              <div class="flex items-center gap-1 shrink-0">
                {#if isCodex || claudeReset}
                  <Tooltip
                    text={resetCreditCount > 0
                      ? claudeReset
                        ? `Use your reset now (${resetCreditCount} left, use by ${formatCreditDate(claudeReset.expiresAt)}) · refills ${formatClaudeResetClears(claudeReset.clears)}`
                        : `Use one ${resetLabel}. Available: ${resetCreditCount}`
                      : `No ${resetLabel}s available`}
                  >
                    <button
                      type="button"
                      onclick={() => (resetConfirmState = { connection: conn, resetCreditCount })}
                      disabled={resetCreditCount <= 0 || isLoading || rowBusy}
                      aria-label={resetCreditCount > 0
                        ? `Use one ${resetLabel}. ${resetCreditCount} available.`
                        : `No ${resetLabel}s available`}
                      class={`flex h-8 min-w-10 items-center justify-center gap-1 rounded-lg border px-2 text-[11px] font-medium tabular-nums transition-colors focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary/60 disabled:cursor-not-allowed disabled:opacity-60 ${
                        resetCreditCount > 0
                          ? "border-primary/30 bg-primary/5 text-primary hover:bg-primary/10"
                          : "lg-inset text-text-muted"
                      }`}
                    >
                      <span class={`material-symbols-outlined text-[15px] ${isResettingLimit ? "animate-spin" : ""}`}>
                        {isResettingLimit ? "progress_activity" : "restart_alt"}
                      </span>
                      <span>{resetCreditCount}</span>
                    </button>
                  </Tooltip>
                  <Tooltip text={isCodex ? "View Codex reset credit expiry" : "View Claude Code reset expiry"}>
                    <button
                      type="button"
                      onclick={() => (isCodex ? handleViewCodexResetCredits(conn) : handleViewClaudeResets(conn, claudeReset))}
                      disabled={isLoading || rowBusy}
                      aria-label={isCodex ? "View Codex reset credit expiry" : "View Claude Code reset expiry"}
                      class="flex h-8 w-8 items-center justify-center rounded-lg border border-black/10 text-text-muted transition-colors hover:bg-black/5 hover:text-primary disabled:cursor-not-allowed disabled:opacity-50 dark:border-white/10 dark:hover:bg-white/5"
                    >
                      <span class="material-symbols-outlined text-[17px]">schedule</span>
                    </button>
                  </Tooltip>
                {/if}

                {#if AUTO_PING_SETTINGS_KEYS[conn.provider] && conn.authType === "oauth"}
                  {@const cfg = autoPingConfigs[conn.provider] || {}}
                  {@const isReactive = cfg.connections?.[conn.id] === true}
                  {@const sched = cfg.schedules?.[conn.id]}
                  {@const isSchedule = sched?.enabled === true}
                  {@const isActivePing = isReactive || isSchedule}
                  {@const activeModes = [
                    ...(isReactive ? ["On reset"] : []),
                    ...(isSchedule ? [`Scheduled (${getScheduleSlotLabels(sched).join(" / ") || "active"})`] : []),
                  ]}
                  {@const tooltipText =
                    activeModes.length > 0
                      ? `Auto-ping active: ${activeModes.join(" + ")}. Click to configure.`
                      : conn.provider === "codex"
                        ? "Auto-starts the next 5h Codex window after reset or on schedule. Click to configure."
                        : "Auto-starts a new window on quota reset or fixed schedule. Click to configure."}
                  <Tooltip text={tooltipText}>
                    <button
                      type="button"
                      onclick={() => (scheduleConnection = conn)}
                      aria-label="Configure auto-ping"
                      class={`flex h-8 w-8 items-center justify-center rounded-lg transition-colors hover:bg-black/5 dark:hover:bg-white/5 ${isActivePing ? "text-primary" : "text-text-muted"}`}
                    >
                      <span class="material-symbols-outlined text-[18px]">bolt</span>
                    </button>
                  </Tooltip>
                {/if}

                <Tooltip text="Refresh quota">
                  <button
                    type="button"
                    onclick={() => refreshProvider(conn.id, conn.provider)}
                    disabled={isLoading || rowBusy}
                    aria-label="Refresh quota"
                    class="flex h-8 w-8 items-center justify-center rounded-lg hover:bg-black/5 dark:hover:bg-white/5 transition-colors disabled:opacity-50"
                  >
                    <span class={`material-symbols-outlined text-[18px] text-text-muted ${isLoading ? "animate-spin" : ""}`}>
                      refresh
                    </span>
                  </button>
                </Tooltip>

                <Tooltip text="Edit connection">
                  <button
                    type="button"
                    onclick={() => {
                      selectedConnection = conn;
                      showEditModal = true;
                    }}
                    disabled={rowBusy}
                    aria-label="Edit connection"
                    class="flex h-8 w-8 items-center justify-center rounded-lg hover:bg-black/5 dark:hover:bg-white/5 text-text-muted hover:text-primary transition-colors disabled:opacity-50"
                  >
                    <span class="material-symbols-outlined text-[18px]">edit</span>
                  </button>
                </Tooltip>

                <Tooltip text="Delete connection">
                  <button
                    type="button"
                    onclick={() => handleDeleteConnection(conn.id)}
                    disabled={rowBusy}
                    aria-label="Delete connection"
                    class="flex h-8 w-8 items-center justify-center rounded-lg hover:bg-red-500/10 text-red-500 transition-colors disabled:opacity-50"
                  >
                    <span class={`material-symbols-outlined text-[18px] ${deletingId === conn.id ? "animate-pulse" : ""}`}>
                      delete
                    </span>
                  </button>
                </Tooltip>

                <div
                  class="inline-flex items-center pl-0.5"
                  title={(conn.isActive ?? true) ? "Disable connection" : "Enable connection"}
                >
                  <Toggle
                    size="sm"
                    checked={conn.isActive ?? true}
                    disabled={rowBusy}
                    onChange={(nextActive) => handleToggleConnectionActive(conn.id, nextActive)}
                  />
                </div>
              </div>
            </div>
          </div>

          <div class="px-2 py-1.5">
            {#if isLoading}
              <div class="text-center py-5 text-text-muted">
                <span class="material-symbols-outlined text-[28px] animate-spin">progress_activity</span>
              </div>
            {:else if error}
              <div class="text-center py-5">
                <span class="material-symbols-outlined text-[28px] text-red-500">error</span>
                <p class="mt-1.5 text-xs text-text-muted">{error}</p>
              </div>
            {:else if !quota?.message || rawQuotas.length > 0}
              <QuotaTable
                quotas={visibleQuotas}
                compact
                sortMode="default"
                showSortLabel={conn.provider === "codex" && quotaSortMode !== "default"}
                onHideQuota={(quotaRow) => handleHideQuota(conn.provider, quotaRow)}
              />
            {/if}

            {#if usageCredential && !isLoading && rawQuotas.length === 0}
              <div class="flex flex-col items-center justify-center gap-2 py-5 text-center">
                <span class="material-symbols-outlined text-[26px] text-text-muted">key</span>
                <p class="max-w-[280px] text-xs leading-relaxed text-text-muted">{usageCredential.prompt}</p>
                <Button size="sm" variant="secondary" icon="add" onClick={() => (usageCredentialConnection = conn)}>
                  Add {usageCredential.title}
                </Button>
              </div>
            {/if}

            {#if quota?.message && !error && !isLoading}
              <p
                class={rawQuotas.length > 0
                  ? "mt-2 px-1 text-[10px] leading-relaxed text-text-muted"
                  : usageCredential
                    ? "px-2 pb-4 text-center text-[10px] leading-relaxed text-text-muted"
                    : "py-5 text-center text-xs text-text-muted"}
              >
                {quota.message}
              </p>
            {/if}

            {#if hiddenQuotaRows.length > 0}
              <div class="mt-2 flex min-w-0 items-center gap-1 border-t border-black/5 pt-2 text-[10px] text-text-muted dark:border-white/5">
                <span class="material-symbols-outlined shrink-0 text-[14px]">visibility_off</span>
                <span class="shrink-0">Hidden:</span>
                <div class="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto whitespace-nowrap pb-2">
                  {#each hiddenQuotaRows as quotaRow (getQuotaVisibilityKey(quotaRow))}
                    <button
                      type="button"
                      onclick={() => handleShowQuota(conn.provider, quotaRow)}
                      class="shrink-0 rounded-md border border-black/10 px-1.5 py-0.5 transition-colors hover:bg-black/5 hover:text-text-primary dark:border-white/10 dark:hover:bg-white/5"
                      title="Show this quota row"
                    >
                      {quotaRow.name}
                    </button>
                  {/each}
                </div>
              </div>
            {/if}
          </div>
        </Card>
      {/each}
    </div>

    {#if pagination.totalPages > 1}
      <div class="rounded-xl border border-border bg-surface-2 px-3 py-2">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <span class="text-xs text-text-muted">{connectionsPageSummary}</span>
          <div class="flex flex-wrap items-center gap-2">
            <select
              value={isCustomPageSize ? "custom" : String(pageSize)}
              onchange={(event) => {
                const nextValue = event.currentTarget.value;
                if (nextValue === "custom") return;
                const nextPageSize = Number.parseInt(nextValue, 10);
                if (Number.isFinite(nextPageSize)) {
                  currentPage = 1;
                  pageSize = nextPageSize;
                  customPageSizeInput = String(nextPageSize);
                }
              }}
              class="h-9 rounded-full px-3 text-xs text-text-primary lg-inset outline-none transition-colors hover:bg-black/5 dark:hover:bg-white/10"
              aria-label="Accounts per page"
            >
              {#each ACCOUNT_PAGE_SIZE_OPTIONS as option (option)}
                <option value={String(option)}>{option} / page</option>
              {/each}
              <option value="custom">Custom</option>
            </select>
            <input
              type="number"
              min="1"
              max={String(ACCOUNT_PAGE_SIZE_MAX)}
              inputmode="numeric"
              value={customPageSizeInput}
              oninput={(event) => (customPageSizeInput = event.currentTarget.value)}
              onblur={() => {
                const parsedValue = Number.parseInt(customPageSizeInput, 10);
                if (!Number.isFinite(parsedValue)) {
                  customPageSizeInput = String(pageSize);
                  return;
                }
                const nextPageSize = Math.min(ACCOUNT_PAGE_SIZE_MAX, Math.max(1, parsedValue));
                currentPage = 1;
                pageSize = nextPageSize;
                customPageSizeInput = String(nextPageSize);
              }}
              onkeydown={(event) => {
                if (event.key !== "Enter") return;
                const parsedValue = Number.parseInt(customPageSizeInput, 10);
                if (!Number.isFinite(parsedValue)) {
                  customPageSizeInput = String(pageSize);
                  return;
                }
                const nextPageSize = Math.min(ACCOUNT_PAGE_SIZE_MAX, Math.max(1, parsedValue));
                currentPage = 1;
                pageSize = nextPageSize;
                customPageSizeInput = String(nextPageSize);
              }}
              class="h-8 w-20 rounded-[12px] lg-inset px-2 text-xs text-text-primary outline-none transition-colors hover:bg-black/5 dark:hover:bg-white/10"
              aria-label="Custom accounts per page"
              placeholder="Custom"
            />
            <span class="text-xs text-text-muted">Page {pagination.page} / {pagination.totalPages}</span>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              onclick={() => (currentPage = 1)}
              disabled={pagination.page <= 1 || connectionsLoading || refreshingAll}
              class="flex h-8 items-center rounded-lg border border-black/10 px-3 text-xs text-text-primary transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:border-white/10 dark:hover:bg-white/5"
            >
              First Page
            </button>
            <button
              type="button"
              onclick={() => (currentPage = Math.max(1, currentPage - 1))}
              disabled={pagination.page <= 1 || connectionsLoading || refreshingAll}
              class="flex h-8 w-8 items-center justify-center rounded-lg border border-black/10 text-text-primary transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:border-white/10 dark:hover:bg-white/5"
              aria-label="Previous accounts page"
            >
              <span class="material-symbols-outlined text-[16px]">chevron_left</span>
            </button>
            <button
              type="button"
              onclick={() => (currentPage = Math.min(pagination.totalPages, currentPage + 1))}
              disabled={pagination.page >= pagination.totalPages || connectionsLoading || refreshingAll}
              class="flex h-8 w-8 items-center justify-center rounded-lg border border-black/10 text-text-primary transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:border-white/10 dark:hover:bg-white/5"
              aria-label="Next accounts page"
            >
              <span class="material-symbols-outlined text-[16px]">chevron_right</span>
            </button>
            <button
              type="button"
              onclick={() => (currentPage = pagination.totalPages)}
              disabled={pagination.page >= pagination.totalPages || connectionsLoading || refreshingAll}
              class="flex h-8 items-center rounded-lg border border-black/10 px-3 text-xs text-text-primary transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:border-white/10 dark:hover:bg-white/5"
            >
              Last Page
            </button>
          </div>
        </div>
      </div>
    {/if}

    <ConfirmModal
      isOpen={Boolean(resetConfirmState)}
      onClose={() => {
        if (!resettingLimitId) resetConfirmState = null;
      }}
      onConfirm={async () => {
        const connection = resetConfirmState?.connection;
        if (!connection) return;
        await handleResetCodexLimit(connection.id, connection.provider);
        resetConfirmState = null;
      }}
      title={resetConfirmState?.connection?.provider === "claude" ? "Reset Claude limits?" : "Reset Codex limit?"}
      message={resetConfirmState?.connection?.provider === "claude"
        ? `Refills your ${formatClaudeResetClears(quotaData[resetConfirmState.connection.id]?.raw?.resetCredits?.clears)} now for ${getConnectionLabel(resetConfirmState.connection) || "this account"} · your weekly reset day stays ${formatCreditDate(quotaData[resetConfirmState.connection.id]?.raw?.resetCredits?.weeklyResetsAt)}. This cannot be undone. Resets left: ${resetConfirmState.resetCreditCount ?? 0}.`
        : `Use 1 Codex reset credit for ${getConnectionLabel(resetConfirmState?.connection || {}) || "this account"}. This cannot be undone. Remaining credits: ${resetConfirmState?.resetCreditCount ?? 0}.`}
      confirmText="Reset limit"
      cancelText="Cancel"
      variant="danger"
      loading={Boolean(resettingLimitId)}
    />

    {#if resetCreditsState}
      <div class="fixed inset-0 z-50 flex items-center justify-center px-4">
        <!-- svelte-ignore a11y_click_events_have_key_events -->
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <div class="absolute inset-0 lg-scrim" aria-hidden="true" onclick={() => (resetCreditsState = null)}></div>
        <div
          bind:this={resetCreditsPanelEl}
          role="dialog"
          aria-modal="true"
          aria-label="Reset credit expiry"
          tabindex={-1}
          class="relative lg-glass-strong w-full max-w-2xl overflow-hidden rounded-[28px] border border-border lg-materialize"
        >
          <div class="flex items-start justify-between gap-3 border-b border-border px-4 py-3">
            <div class="min-w-0">
              <h3 class="text-base font-semibold text-text-primary">
                {resetCreditsState.data?.kind === "claude" ? "Claude Code Limit Resets" : "Codex Reset Credit Expiry"}
              </h3>
              <p class="mt-0.5 truncate text-xs text-text-muted">
                {getConnectionLabel(resetCreditsState.connection) ||
                  (resetCreditsState.data?.kind === "claude" ? "Claude account" : "Codex account")}
              </p>
            </div>
            <button
              type="button"
              onclick={() => (resetCreditsState = null)}
              class="flex h-8 w-8 items-center justify-center rounded-lg text-text-muted transition-colors hover:bg-black/5 hover:text-text-primary dark:hover:bg-white/5"
              aria-label="Close reset credit expiry modal"
            >
              <span class="material-symbols-outlined text-[18px]">close</span>
            </button>
          </div>

          <div class="max-h-[70vh] overflow-auto p-4">
            {#if resetCreditsState.loading}
              <div class="flex items-center justify-center gap-2 py-10 text-sm text-text-muted">
                <span class="material-symbols-outlined animate-spin text-[20px]">progress_activity</span>
                Loading reset credits...
              </div>
            {:else if resetCreditsState.error}
              <div class="rounded-xl border border-red-500/20 bg-red-500/10 px-3 py-2 text-sm text-red-600 dark:text-red-300">
                {resetCreditsState.error}
              </div>
            {:else if resetCreditsState.data?.kind === "claude" && resetCreditsState.data.grants?.length}
              <div class="space-y-3">
                <div class="flex items-center justify-between rounded-xl border border-border bg-surface-2 px-3 py-2 text-xs text-text-muted">
                  <span>{resetCreditsState.data.availableCount ?? 0} reset{resetCreditsState.data.availableCount === 1 ? "" : "s"} left</span>
                  <span>Weekly reset day: {formatCreditDate(resetCreditsState.data.weeklyResetsAt)}</span>
                </div>
                <div class="overflow-x-auto rounded-xl border border-black/10 dark:border-white/10">
                  <table class="w-full min-w-[560px] text-left text-sm">
                    <thead class="bg-black/[0.03] text-xs uppercase tracking-wide text-text-muted dark:bg-white/[0.04]">
                      <tr>
                        <th class="px-3 py-2 font-medium">Reset</th>
                        <th class="px-3 py-2 font-medium">Left</th>
                        <th class="px-3 py-2 font-medium">Refills</th>
                        <th class="px-3 py-2 font-medium">Use By</th>
                        <th class="px-3 py-2 font-medium">Remaining</th>
                      </tr>
                    </thead>
                    <tbody>
                      {#each resetCreditsState.data.grants || [] as grant (grant.id)}
                        <tr class="border-t border-black/5 dark:border-white/5">
                          <td class="px-3 py-2">
                            <div class="text-text-primary">{grant.label || grant.id}</div>
                            <span class="mt-1 inline-block rounded-full bg-primary/10 px-2 py-0.5 text-xs font-medium text-primary">
                              {claudeGrantStatus(grant)}
                            </span>
                          </td>
                          <td class="whitespace-nowrap px-3 py-2 font-medium tabular-nums text-text-primary">{grant.resetsLeft} / {grant.resetsTotal}</td>
                          <td class="px-3 py-2 text-text-muted">{formatClaudeResetClears(grant.clears)}</td>
                          <td class="px-3 py-2 text-text-primary">{formatCreditDate(grant.endsAt)}</td>
                          <td class="whitespace-nowrap px-3 py-2 font-medium text-text-primary">{formatTimeRemaining(grant.endsAt)}</td>
                        </tr>
                      {/each}
                    </tbody>
                  </table>
                </div>
              </div>
            {:else if resetCreditsState.data?.credits?.length}
              <div class="space-y-3">
                <div class="flex items-center justify-between rounded-xl border border-border bg-surface-2 px-3 py-2 text-xs text-text-muted">
                  <span>{resetCreditsState.data.credits.length} reset credit{resetCreditsState.data.credits.length === 1 ? "" : "s"}</span>
                  <span>{resetCreditsState.data.availableCount ?? 0} available</span>
                </div>
                <div class="overflow-x-auto rounded-xl border border-black/10 dark:border-white/10">
                  <table class="w-full min-w-[560px] text-left text-sm">
                    <thead class="bg-black/[0.03] text-xs uppercase tracking-wide text-text-muted dark:bg-white/[0.04]">
                      <tr>
                        <th class="px-3 py-2 font-medium">Status</th>
                        <th class="px-3 py-2 font-medium">Granted At</th>
                        <th class="px-3 py-2 font-medium">Expires At</th>
                        <th class="px-3 py-2 font-medium">Remaining</th>
                      </tr>
                    </thead>
                    <tbody>
                      {#each resetCreditsState.data.credits as credit, index (`${credit.status}-${credit.expiresAt || index}`)}
                        <tr class="border-t border-black/5 dark:border-white/5">
                          <td class="px-3 py-2">
                            <span class="rounded-full bg-primary/10 px-2 py-0.5 text-xs font-medium text-primary">
                              {credit.status || "unknown"}
                            </span>
                          </td>
                          <td class="px-3 py-2 text-text-muted">{formatCreditDate(credit.grantedAt)}</td>
                          <td class="px-3 py-2 text-text-primary">{formatCreditDate(credit.expiresAt)}</td>
                          <td class="px-3 py-2 font-medium text-text-primary">{formatTimeRemaining(credit.expiresAt)}</td>
                        </tr>
                      {/each}
                    </tbody>
                  </table>
                </div>
              </div>
            {:else}
              <div class="rounded-xl border border-border bg-surface-2 px-3 py-8 text-center text-sm text-text-muted">
                {resetCreditsState.data?.kind === "claude"
                  ? "No limit resets available for this account."
                  : "No reset credit details returned for this account."}
              </div>
            {/if}
          </div>
        </div>
      </div>
    {/if}

    {#if usageCredentialConnection}
      <UsageCredentialModal
        isOpen={true}
        connection={usageCredentialConnection}
        credential={AI_PROVIDERS?.[usageCredentialConnection.provider]?.usageCredential}
        onClose={() => (usageCredentialConnection = null)}
        onSaved={() => {
          fetchQuota(usageCredentialConnection.id, usageCredentialConnection.provider, { force: true });
        }}
      />
    {/if}

    <EditConnectionModal
      isOpen={showEditModal}
      connection={selectedConnection}
      {proxyPools}
      onSave={handleUpdateConnection}
      onClose={() => {
        showEditModal = false;
        selectedConnection = null;
      }}
    />

    {#if scheduleConnection}
      <AutoPingScheduleModal
        isOpen={!!scheduleConnection}
        onClose={() => (scheduleConnection = null)}
        connection={scheduleConnection}
        reactive={autoPingConfigs[scheduleConnection.provider]?.connections?.[scheduleConnection.id] === true}
        schedule={autoPingConfigs[scheduleConnection.provider]?.schedules?.[scheduleConnection.id] || null}
        onSave={(result) => handleSaveAutoPing(scheduleConnection.id, scheduleConnection.provider, result)}
      />
    {/if}
  </div>
{/if}
