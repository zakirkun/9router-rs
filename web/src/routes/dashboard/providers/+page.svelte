<script>
  import { onMount } from "svelte";
  import {
    Card,
    CardSkeleton,
    Badge,
    Button,
    Toggle,
    Modal,
  } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import { getProviderIconSrc } from "$lib/shared/utils/providerIcon";
  import {
    FREE_PROVIDERS,
    FREE_TIER_PROVIDERS,
    OAUTH_PROVIDERS,
    APIKEY_PROVIDERS,
    WEB_COOKIE_PROVIDERS,
    OPENAI_COMPATIBLE_PREFIX,
    ANTHROPIC_COMPATIBLE_PREFIX,
  } from "$lib/shared/constants/providers";
  import { getErrorCode, getRelativeTime } from "$lib/shared/utils";
  import { useNotificationStore } from "$lib/store/notificationStore";
  import { useHeaderSearchStore } from "$lib/store/headerSearchStore";
  import { useHeaderFilterStore } from "$lib/store/headerFilterStore";
  import AddCompatibleModal from "./components/AddCompatibleModal.svelte";
  import { STATUS_FILTER_OPTIONS, matchesStatusFilter } from "./utils";

  function getConnectionErrorTag(connection) {
    if (!connection) return null;

    const explicitType = connection.lastErrorType;
    if (explicitType === "runtime_error") return "RUNTIME";
    if (
      explicitType === "upstream_auth_error" ||
      explicitType === "auth_missing" ||
      explicitType === "token_refresh_failed" ||
      explicitType === "token_expired"
    )
      return "AUTH";
    if (explicitType === "upstream_rate_limited") return "429";
    if (explicitType === "upstream_unavailable") return "5XX";
    if (explicitType === "network_error") return "NET";

    const numericCode = Number(connection.errorCode);
    if (Number.isFinite(numericCode) && numericCode >= 400)
      return String(numericCode);

    const fromMessage = getErrorCode(connection.lastError);
    if (fromMessage === "401" || fromMessage === "403") return "AUTH";
    if (fromMessage && fromMessage !== "ERR") return fromMessage;

    const msg = (connection.lastError || "").toLowerCase();
    if (
      msg.includes("runtime") ||
      msg.includes("not runnable") ||
      msg.includes("not installed")
    )
      return "RUNTIME";
    if (
      msg.includes("invalid api key") ||
      msg.includes("token invalid") ||
      msg.includes("revoked") ||
      msg.includes("unauthorized")
    )
      return "AUTH";

    return "ERR";
  }

  const APIKEY_INITIAL_VISIBLE = 20;

  let connections = $state([]);
  let providerNodes = $state([]);
  let loading = $state(true);
  let showAllApikey = $state(false);
  let showAddCompatibleModal = $state(false);
  let showAddAnthropicCompatibleModal = $state(false);
  let testingMode = $state(null);
  let testResults = $state(null);

  const statusFilter = $derived($useHeaderFilterStore.value);
  const searchQuery = $derived($useHeaderSearchStore.query);
  const notify = useNotificationStore.getState();

  onMount(() => {
    useHeaderSearchStore.getState().register("Search providers...");
    return () => useHeaderSearchStore.getState().unregister();
  });

  onMount(() => {
    useHeaderFilterStore.getState().register(STATUS_FILTER_OPTIONS, "all");
    return () => useHeaderFilterStore.getState().unregister();
  });

  const matchSearch = (name) => {
    if (!searchQuery.trim()) return true;
    if (!name) return false;
    return name.toLowerCase().includes(searchQuery.trim().toLowerCase());
  };

  const sortByPriority = (entries, authType) =>
    [...entries].sort(([ka, a], [kb, b]) => {
      const pa = a.priority ?? 999;
      const pb = b.priority ?? 999;
      if (pa !== pb) return pa - pb;
      const sa = getProviderStats(ka, authType);
      const sb = getProviderStats(kb, authType);
      const ca = sa.connected > 0 ? 1 : 0;
      const cb = sb.connected > 0 ? 1 : 0;
      if (ca !== cb) return cb - ca;
      return (a.name || "").localeCompare(b.name || "");
    });

  const sortItemsByPriority = (items, authType) =>
    [...items].sort((a, b) => {
      const pa = a.priority ?? 999;
      const pb = b.priority ?? 999;
      if (pa !== pb) return pa - pb;
      const sa = getProviderStats(a.id, authType);
      const sb = getProviderStats(b.id, authType);
      const ca = sa.connected > 0 ? 1 : 0;
      const cb = sb.connected > 0 ? 1 : 0;
      if (ca !== cb) return cb - ca;
      return (a.name || "").localeCompare(b.name || "");
    });
  void sortItemsByPriority;

  onMount(() => {
    const fetchData = async () => {
      try {
        const [connectionsRes, nodesRes] = await Promise.all([
          fetch("/api/providers"),
          fetch("/api/provider-nodes"),
        ]);
        const connectionsData = await connectionsRes.json();
        const nodesData = await nodesRes.json();
        if (connectionsRes.ok)
          connections = connectionsData.connections || [];
        if (nodesRes.ok) providerNodes = nodesData.nodes || [];
      } catch (error) {
        console.log("Error fetching data:", error);
      } finally {
        loading = false;
      }
    };
    fetchData();
  });

  const getProviderStats = (providerId, authType) => {
    const authTypes = Array.isArray(authType) ? authType : [authType];
    const providerConnections = connections.filter(
      (c) => c.provider === providerId && authTypes.includes(c.authType),
    );

    const getEffectiveStatus = (conn) => {
      const isCooldown = Object.entries(conn).some(
        ([k, v]) =>
          k.startsWith("modelLock_") && v && new Date(v).getTime() > Date.now(),
      );
      return conn.testStatus === "unavailable" && !isCooldown
        ? "active"
        : conn.testStatus;
    };

    const connected = providerConnections.filter((c) => {
      const status = getEffectiveStatus(c);
      return status === "active" || status === "success";
    }).length;

    const errorConns = providerConnections.filter((c) => {
      const status = getEffectiveStatus(c);
      return (
        status === "error" || status === "expired" || status === "unavailable"
      );
    });

    const error = errorConns.length;
    const total = providerConnections.length;
    const allDisabled =
      total > 0 && providerConnections.every((c) => c.isActive === false);

    const latestError = errorConns.sort(
      (a, b) => new Date(b.lastErrorAt || 0) - new Date(a.lastErrorAt || 0),
    )[0];
    const errorCode = latestError ? getConnectionErrorTag(latestError) : null;
    const errorTime = latestError?.lastErrorAt
      ? getRelativeTime(latestError.lastErrorAt)
      : null;

    return { connected, error, total, errorCode, errorTime, allDisabled };
  };

  const matchStatus = (stats, isNoAuth) =>
    matchesStatusFilter(statusFilter, stats, isNoAuth);

  // Toggle all connections for a provider on/off. authType may be a single
  // string or an array (kiro counts oauth + api_key/apikey together).
  const handleToggleProvider = async (providerId, authType, newActive) => {
    const authTypes = Array.isArray(authType) ? authType : [authType];
    const matches = (c) =>
      c.provider === providerId && authTypes.includes(c.authType);
    const providerConns = connections.filter(matches);
    connections = connections.map((c) => (matches(c) ? { ...c, isActive: newActive } : c));
    await Promise.allSettled(
      providerConns.map((c) =>
        fetch(`/api/providers/${c.id}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ isActive: newActive }),
        }),
      ),
    );
  };

  const handleBatchTest = async (mode, providerId = null) => {
    if (testingMode) return;
    testingMode = mode === "provider" ? providerId : mode;
    testResults = null;
    try {
      const res = await fetch("/api/providers/test-batch", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode, providerId }),
      });
      const data = await res.json();
      testResults = data;
      if (data.summary) {
        const { passed, failed, total } = data.summary;
        if (failed === 0) notify.success(`All ${total} tests passed`);
        else notify.warning(`${passed}/${total} passed, ${failed} failed`);
      }
    } catch {
      testResults = { error: "Test request failed" };
      notify.error("Provider test failed");
    } finally {
      testingMode = null;
    }
  };

  // Dual-auth providers (oauth + apikey) store API keys as authType "apikey"
  // (and sometimes "api_key"). Card stats must count both so totals match detail.
  // kiro has no authModes in registry but accepts both (headless uses "api_key").
  const dualAuthTypes = (info, key) => {
    if (key === "kiro") return ["oauth", "apikey", "api_key"];
    const modes = info?.authModes;
    // Free-tier and API-key providers default to supporting apikey even when the
    // registry entry omits authModes (e.g. cloudflare-ai, byteplus, ollama,
    // vertex) — otherwise their apikey connections are invisible on the grid card.
    if (!Array.isArray(modes)) {
      return key in FREE_TIER_PROVIDERS || key in APIKEY_PROVIDERS
        ? ["oauth", "apikey", "api_key"]
        : "oauth";
    }
    if (!modes.includes("apikey")) return "oauth";
    return ["oauth", "apikey", "api_key"];
  };

  const compatibleProviders = $derived(
    providerNodes
      .filter((node) => node.type === "openai-compatible")
      .map((node) => ({
        id: node.id,
        name: node.name || "OpenAI Compatible",
        color: "#10A37F",
        textIcon: "OC",
        apiType: node.apiType,
      }))
      .filter(
        (p) => matchSearch(p.name) && matchStatus(getProviderStats(p.id, "apikey")),
      )
  );

  const anthropicCompatibleProviders = $derived(
    providerNodes
      .filter((node) => node.type === "anthropic-compatible")
      .map((node) => ({
        id: node.id,
        name: node.name || "Anthropic Compatible",
        color: "#D97757",
        textIcon: "AC",
      }))
      .filter(
        (p) => matchSearch(p.name) && matchStatus(getProviderStats(p.id, "apikey")),
      )
  );

  const oauthEntries = $derived(
    sortByPriority(
      Object.entries(OAUTH_PROVIDERS).filter(
        ([key, info]) =>
          !info.hidden &&
          matchSearch(info.name) &&
          matchStatus(getProviderStats(key, dualAuthTypes(info, key)), info.noAuth),
      ),
      "oauth",
    )
  );

  const freeEntries = $derived(
    Object.entries(FREE_PROVIDERS)
      .filter(
        ([key, info]) =>
          !info.hidden &&
          matchSearch(info.name) &&
          matchStatus(getProviderStats(key, dualAuthTypes(info, key)), info.noAuth),
      )
      .sort(([, a], [, b]) => (b.noAuth ? 1 : 0) - (a.noAuth ? 1 : 0))
  );

  // Free Tier cards may be oauth-only (e.g. kimchi) or dual-auth, so count via
  // dualAuthTypes per provider instead of a fixed "apikey" — otherwise oauth
  // connections are invisible here (mismatch with the detail page).
  const freeTierEntries = $derived(
    Object.entries(FREE_TIER_PROVIDERS)
      .filter(
        ([key, info]) =>
          !info.hidden &&
          matchSearch(info.name) &&
          (info.serviceKinds ?? ["llm"]).includes("llm") &&
          matchStatus(getProviderStats(key, dualAuthTypes(info, key)), info.noAuth),
      )
      .sort(([ka, a], [kb, b]) => {
        const pa = a.priority ?? 999;
        const pb = b.priority ?? 999;
        if (pa !== pb) return pa - pb;
        const noAuthDiff = (b.noAuth ? 1 : 0) - (a.noAuth ? 1 : 0);
        if (noAuthDiff !== 0) return noAuthDiff;
        const ca = getProviderStats(ka, dualAuthTypes(a, ka)).connected > 0 ? 0 : 1;
        const cb = getProviderStats(kb, dualAuthTypes(b, kb)).connected > 0 ? 0 : 1;
        if (ca !== cb) return ca - cb;
        return (a.name || "").localeCompare(b.name || "");
      })
  );

  // API Key: connected providers first, then alphabetical by name
  const apikeyEntries = $derived(
    Object.entries(APIKEY_PROVIDERS)
      .filter(
        ([key, info]) =>
          !info.hidden &&
          (info.serviceKinds ?? ["llm"]).includes("llm") &&
          matchSearch(info.name) &&
          matchStatus(getProviderStats(key, dualAuthTypes(info, key)), info.noAuth),
      )
      .sort(([ka, a], [kb, b]) => {
        const ca = getProviderStats(ka, dualAuthTypes(a, ka)).total > 0 ? 0 : 1;
        const cb = getProviderStats(kb, dualAuthTypes(b, kb)).total > 0 ? 0 : 1;
        if (ca !== cb) return ca - cb;
        return (a.name || "").localeCompare(b.name || "");
      })
  );

  const isApikeySearching = $derived(!!searchQuery.trim() || statusFilter !== "all");
  const visibleApikeyEntries = $derived(
    isApikeySearching || showAllApikey
      ? apikeyEntries
      : apikeyEntries.slice(0, APIKEY_INITIAL_VISIBLE)
  );
  const hiddenApikeyCount = $derived(apikeyEntries.length - APIKEY_INITIAL_VISIBLE);

  // Web Cookie: providers authenticated by a pasted browser/session cookie
  // (connections are stored with authType "cookie" — see POST /api/providers).
  const webCookieEntries = $derived(
    Object.entries(WEB_COOKIE_PROVIDERS)
      .filter(
        ([key, info]) =>
          !info.hidden &&
          (info.serviceKinds ?? ["llm"]).includes("llm") &&
          matchSearch(info.name) &&
          matchStatus(getProviderStats(key, "cookie"), info.noAuth),
      )
      .sort(([ka, a], [kb, b]) => {
        const ca = getProviderStats(ka, "cookie").total > 0 ? 0 : 1;
        const cb = getProviderStats(kb, "cookie").total > 0 ? 0 : 1;
        if (ca !== cb) return ca - cb;
        return (a.name || "").localeCompare(b.name || "");
      })
  );

  const hasAnyResult = $derived(
    oauthEntries.length > 0 ||
    freeEntries.length > 0 ||
    freeTierEntries.length > 0 ||
    apikeyEntries.length > 0 ||
    webCookieEntries.length > 0 ||
    compatibleProviders.length > 0 ||
    anthropicCompatibleProviders.length > 0
  );

  function getApiKeyIconPath(providerId, provider) {
    const isCompatible = providerId.startsWith(OPENAI_COMPATIBLE_PREFIX);
    const isAnthropicCompatible = providerId.startsWith(ANTHROPIC_COMPATIBLE_PREFIX);
    if (isCompatible && provider.apiType)
      return provider.apiType === "responses"
        ? "/providers/oai-r.png"
        : "/providers/oai-cc.png";
    if (isAnthropicCompatible) return "/providers/anthropic-m.png";
    return getProviderIconSrc(provider.id);
  }
</script>

{#snippet statusDisplay(connected, error, errorCode)}
  {#if connected > 0}
    <Badge variant="success" size="sm" dot>
      {connected} Connected
    </Badge>
  {/if}
  {#if error > 0}
    <Badge variant="error" size="sm" dot>
      {errorCode ? `${error} Error (${errorCode})` : `${error} Error`}
    </Badge>
  {/if}
  {#if !(connected > 0) && !(error > 0)}
    <span class="text-text-muted">No connections</span>
  {/if}
{/snippet}

{#snippet providerCard(providerId, provider, stats, authType, onToggle)}
  {@const { connected, error, errorCode, errorTime, allDisabled } = stats}
  {@const isNoAuth = !!provider.noAuth}
  <div class="group relative min-w-0">
    <a href={`/dashboard/providers/${providerId}`} class="block">
      <Card
        padding="xs"
        class={`h-full hover:bg-black/[0.01] dark:hover:bg-white/[0.01] transition-colors cursor-pointer ${allDisabled ? "opacity-50" : ""}`}
      >
        <div class="flex min-w-0 items-center justify-between gap-3 pr-12">
          <div class="flex min-w-0 items-center gap-3">
            <div
              class="size-8 shrink-0 rounded-lg flex items-center justify-center"
              style:background-color={`${provider.color?.length > 7 ? provider.color : provider.color + "15"}`}
            >
              <ProviderIcon
                src={`/providers/${provider.id}.png`}
                alt={provider.name}
                size={30}
                class="object-contain rounded-lg max-w-[32px] max-h-[32px]"
                fallbackText={provider.textIcon || provider.id.slice(0, 2).toUpperCase()}
                fallbackColor={provider.color}
              />
            </div>
            <div class="min-w-0">
              <h3 class="truncate font-semibold">{provider.name}</h3>
              <div class="flex min-w-0 items-center gap-1.5 text-xs flex-wrap">
                {#if allDisabled}
                  <Badge variant="default" size="sm">
                    <span class="flex items-center gap-1">
                      <span class="material-symbols-outlined text-[12px]">
                        pause_circle
                      </span>
                      Disabled
                    </span>
                  </Badge>
                {:else if isNoAuth}
                  <Badge variant="success" size="sm" dot>Ready</Badge>
                {:else}
                  {@render statusDisplay(connected, error, errorCode)}
                  {#if errorTime}
                    <span class="text-text-muted">{errorTime}</span>
                  {/if}
                {/if}
              </div>
            </div>
          </div>
        </div>
      </Card>
    </a>
    {#if stats.total > 0}
      <div class="absolute right-3 top-1/2 z-10 -translate-y-1/2 opacity-100 transition-opacity sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100">
        <Toggle
          size="sm"
          checked={!allDisabled}
          onChange={(next) => onToggle?.(next)}
          title={allDisabled ? "Enable provider" : "Disable provider"}
        />
      </div>
    {/if}
  </div>
{/snippet}

{#snippet apiKeyProviderCard(providerId, provider, stats, authType, onToggle)}
  {@const { connected, error, errorCode, errorTime, allDisabled } = stats}
  {@const isCompatible = providerId.startsWith(OPENAI_COMPATIBLE_PREFIX)}
  {@const isAnthropicCompatible = providerId.startsWith(ANTHROPIC_COMPATIBLE_PREFIX)}
  <div class="group relative min-w-0">
    <a href={`/dashboard/providers/${providerId}`} class="block">
      <Card
        padding="xs"
        class={`h-full hover:bg-black/[0.01] dark:hover:bg-white/[0.01] transition-colors cursor-pointer ${allDisabled ? "opacity-50" : ""}`}
      >
        <div class="flex min-w-0 items-center justify-between gap-3 pr-12">
          <div class="flex min-w-0 items-center gap-3">
            <div
              class="size-8 shrink-0 rounded-lg flex items-center justify-center"
              style:background-color={`${provider.color?.length > 7 ? provider.color : provider.color + "15"}`}
            >
              <ProviderIcon
                src={getApiKeyIconPath(providerId, provider)}
                alt={provider.name}
                size={30}
                class="object-contain rounded-lg max-w-[30px] max-h-[30px]"
                fallbackText={provider.textIcon || provider.id.slice(0, 2).toUpperCase()}
                fallbackColor={provider.color}
              />
            </div>
            <div class="min-w-0">
              <h3 class="truncate font-semibold">{provider.name}</h3>
              <div class="flex min-w-0 items-center gap-1.5 text-xs flex-wrap">
                {#if allDisabled}
                  <Badge variant="default" size="sm">
                    <span class="flex items-center gap-1">
                      <span class="material-symbols-outlined text-[12px]">
                        pause_circle
                      </span>
                      Disabled
                    </span>
                  </Badge>
                {:else}
                  {@render statusDisplay(connected, error, errorCode)}
                  {#if isCompatible}
                    <Badge variant="default" size="sm">
                      {provider.apiType === "responses" ? "Responses" : "Chat"}
                    </Badge>
                  {/if}
                  {#if isAnthropicCompatible}
                    <Badge variant="default" size="sm">
                      Messages
                    </Badge>
                  {/if}
                  {#if errorTime}
                    <span class="text-text-muted">{errorTime}</span>
                  {/if}
                {/if}
              </div>
            </div>
          </div>
        </div>
      </Card>
    </a>
    {#if stats.total > 0}
      <div class="absolute right-3 top-1/2 z-10 -translate-y-1/2 opacity-100 transition-opacity sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100">
        <Toggle
          size="sm"
          checked={!allDisabled}
          onChange={(next) => onToggle?.(next)}
          title={allDisabled ? "Enable provider" : "Disable provider"}
        />
      </div>
    {/if}
  </div>
{/snippet}

{#snippet providerTestResultsView(results)}
  {#if results.error && !results.results}
    <div class="text-center py-6">
      <span class="material-symbols-outlined text-red-500 text-[32px] mb-2 block">
        error
      </span>
      <p class="text-sm text-red-700 dark:text-red-400">{results.error}</p>
    </div>
  {:else}
    {@const { summary, mode } = results}
    {@const items = results.results || []}
    {@const modeLabel =
      {
        oauth: "OAuth",
        free: "Free",
        apikey: "API Key",
        provider: "Provider",
        all: "All",
      }[mode] || mode}
    <div class="flex min-w-0 flex-col gap-3">
      {#if summary}
        <div class="flex flex-wrap items-center gap-2 text-xs mb-1 sm:gap-3">
          <span class="text-text-muted">{modeLabel} Test</span>
          <span class="px-2 py-0.5 rounded bg-emerald-500/15 text-emerald-700 dark:text-emerald-400 font-medium">
            {summary.passed} passed
          </span>
          {#if summary.failed > 0}
            <span class="px-2 py-0.5 rounded bg-red-500/15 text-red-700 dark:text-red-400 font-medium">
              {summary.failed} failed
            </span>
          {/if}
          <span class="text-text-muted sm:ml-auto">
            {summary.total} tested
          </span>
        </div>
      {/if}
      {#each items as r, i (r.connectionId || i)}
        <div
          class="flex min-w-0 flex-wrap items-center gap-2 rounded-lg bg-black/[0.03] px-3 py-2 text-xs dark:bg-white/[0.03] sm:flex-nowrap"
        >
          <span
            class={`material-symbols-outlined text-[16px] ${r.valid ? "text-emerald-700 dark:text-emerald-400" : "text-red-700 dark:text-red-400"}`}
          >
            {r.valid ? "check_circle" : "error"}
          </span>
          <div class="min-w-0 flex-[1_1_160px]">
            <span class="block truncate font-medium sm:inline">
              {r.connectionName}
            </span>
            <span class="block truncate text-text-muted sm:ml-1.5 sm:inline">
              ({r.provider})
            </span>
          </div>
          {#if r.latencyMs !== undefined}
            <span class="shrink-0 text-text-muted font-mono tabular-nums">
              {r.latencyMs}ms
            </span>
          {/if}
          <span
            class={`shrink-0 text-[10px] uppercase font-bold px-1.5 py-0.5 rounded ${
              r.valid
                ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400"
                : "bg-red-500/15 text-red-700 dark:text-red-400"
            }`}
          >
            {r.valid ? "OK" : r.diagnosis?.type || "ERROR"}
          </span>
        </div>
      {/each}
      {#if items.length === 0}
        <div class="text-center py-4 text-text-muted text-sm">
          No active connections found for this group.
        </div>
      {/if}
    </div>
  {/if}
{/snippet}

{#if loading}
  <div class="flex flex-col gap-8">
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else}
  <div class="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
    {#if !hasAnyResult}
      <div class="text-center py-8 border border-dashed border-border rounded-xl">
        <span class="material-symbols-outlined text-[32px] text-text-muted mb-2">
          search_off
        </span>
        <p class="text-text-muted text-sm">
          No providers match your search or filters
        </p>
      </div>
    {/if}

    <!-- Custom Providers (OpenAI/Anthropic Compatible) — dynamic -->
    <div class="flex flex-col gap-4">
      <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <h2 class="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
          Custom Providers
        </h2>
        <div class="grid grid-cols-1 gap-2 sm:flex sm:w-auto">
          <Button
            size="sm"
            icon="add"
            onClick={() => (showAddAnthropicCompatibleModal = true)}
            class="w-full sm:w-auto"
          >
            Add Anthropic Compatible
          </Button>
          <Button
            size="sm"
            variant="secondary"
            icon="add"
            onClick={() => (showAddCompatibleModal = true)}
            class="w-full sm:w-auto"
          >
            Add OpenAI Compatible
          </Button>
        </div>
      </div>
      {#if compatibleProviders.length === 0 && anthropicCompatibleProviders.length === 0}
        <div class="flex items-center justify-center gap-2 py-2 border border-dashed border-border rounded-xl text-text-muted text-sm">
          <span class="material-symbols-outlined text-[18px]">extension</span>
          <span>No custom providers</span>
        </div>
      {:else}
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {#each [...compatibleProviders, ...anthropicCompatibleProviders] as info (info.id)}
            {@render apiKeyProviderCard(
              info.id,
              info,
              getProviderStats(info.id, "apikey"),
              "compatible",
              (active) => handleToggleProvider(info.id, "apikey", active),
            )}
          {/each}
        </div>
      {/if}
    </div>

    <!-- OAuth Providers -->
    {#if oauthEntries.length > 0}
      <div class="flex flex-col gap-4">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 class="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            OAuth Providers
          </h2>
          <Button
            size="sm"
            variant="secondary"
            icon="play_arrow"
            loading={testingMode === "oauth"}
            onClick={() => handleBatchTest("oauth")}
            disabled={!!testingMode}
            class="w-full sm:w-auto"
            title="Test all OAuth connections"
            aria-label="Test all OAuth connections"
          >
            {testingMode === "oauth" ? "Testing..." : "Test All"}
          </Button>
        </div>
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {#each oauthEntries as [key, info] (key)}
            {@const authTypes = dualAuthTypes(info, key)}
            {@render providerCard(
              key,
              info,
              getProviderStats(key, authTypes),
              "oauth",
              (active) => handleToggleProvider(key, authTypes, active),
            )}
          {/each}
        </div>
      </div>
    {/if}

    <!-- Free Tier Providers -->
    {#if freeEntries.length > 0 || freeTierEntries.length > 0}
      <div class="flex flex-col gap-4">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 class="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            Free Tier Providers
          </h2>
          <Button
            size="sm"
            variant="secondary"
            icon="play_arrow"
            loading={testingMode === "free"}
            onClick={() => handleBatchTest("free")}
            disabled={!!testingMode}
            class="w-full sm:w-auto"
            title="Test all Free connections"
            aria-label="Test all Free provider connections"
          >
            {testingMode === "free" ? "Testing..." : "Test All"}
          </Button>
        </div>
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {#each freeEntries as [key, info] (key)}
            <!-- Dual-auth (e.g. kiro): count/toggle oauth + apikey/api_key so the
                 card total matches the provider detail page. -->
            {@const freeAuthTypes = dualAuthTypes(info, key)}
            {@render providerCard(
              key,
              info,
              getProviderStats(key, freeAuthTypes),
              "free",
              (active) => handleToggleProvider(key, freeAuthTypes, active),
            )}
          {/each}
          {#each freeTierEntries as [key, info] (key)}
            {@const freeAuthTypes = dualAuthTypes(info, key)}
            {@render apiKeyProviderCard(
              key,
              info,
              getProviderStats(key, freeAuthTypes),
              Array.isArray(freeAuthTypes) ? (freeAuthTypes[0] ?? "apikey") : freeAuthTypes,
              (active) => handleToggleProvider(key, freeAuthTypes, active),
            )}
          {/each}
        </div>
      </div>
    {/if}

    <!-- API Key Providers — fixed list -->
    {#if apikeyEntries.length > 0}
      <div class="flex flex-col gap-4">
        <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 class="text-lg sm:text-xl font-semibold flex items-center gap-2 leading-tight">
            API Key Providers{" "}
          </h2>
          <Button
            size="sm"
            variant="secondary"
            icon="play_arrow"
            loading={testingMode === "apikey"}
            onClick={() => handleBatchTest("apikey")}
            disabled={!!testingMode}
            class="w-full sm:w-auto"
            title="Test all API Key connections"
            aria-label="Test all API Key connections"
          >
            {testingMode === "apikey" ? "Testing..." : "Test All"}
          </Button>
        </div>
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2 sm:gap-4 lg:grid-cols-3 xl:grid-cols-4">
          {#each visibleApikeyEntries as [key, info] (key)}
            <!-- Some API-key providers also support OAuth (e.g. OpenDesign Go,
                 OpenCode Go/Zen); count/toggle oauth + apikey/api_key so OAuth
                 connections show on the card and match the detail page. -->
            {@const authTypes = dualAuthTypes(info, key)}
            {@render apiKeyProviderCard(
              key,
              info,
              getProviderStats(key, authTypes),
              "apikey",
              (active) => handleToggleProvider(key, authTypes, active),
            )}
          {/each}
          {#each webCookieEntries as [key, info] (key)}
            {@render apiKeyProviderCard(
              key,
              info,
              getProviderStats(key, "cookie"),
              "cookie",
              (active) => handleToggleProvider(key, "cookie", active),
            )}
          {/each}
        </div>
        {#if !isApikeySearching && !showAllApikey && hiddenApikeyCount > 0}
          <button
            onclick={() => (showAllApikey = true)}
            class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-primary/40 px-3 py-2.5 text-sm font-medium text-primary transition-colors hover:border-primary hover:bg-primary/5"
          >
            <span class="material-symbols-outlined text-[16px]">expand_more</span>
            Show all {apikeyEntries.length} providers
          </button>
        {/if}
      </div>
    {/if}

    <AddCompatibleModal
      variant="openai"
      isOpen={showAddCompatibleModal}
      onClose={() => (showAddCompatibleModal = false)}
      onCreated={(node) => {
        providerNodes = [...providerNodes, node];
        showAddCompatibleModal = false;
      }}
    />
    <AddCompatibleModal
      variant="anthropic"
      isOpen={showAddAnthropicCompatibleModal}
      onClose={() => (showAddAnthropicCompatibleModal = false)}
      onCreated={(node) => {
        providerNodes = [...providerNodes, node];
        showAddAnthropicCompatibleModal = false;
      }}
    />

    <Modal
      isOpen={!!testResults}
      onClose={() => (testResults = null)}
      title="Test Results"
      size="xl"
    >
      {#if testResults}
        {@render providerTestResultsView(testResults)}
      {/if}
    </Modal>
  </div>
{/if}
