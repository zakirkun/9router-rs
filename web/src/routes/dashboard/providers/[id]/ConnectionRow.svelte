<script>
  import { untrack } from "svelte";
  import { getStatusVariant as getConnectionStatusVariant } from "$lib/shared/utils/connectionStatus";
  import { portal } from "$lib/shared/utils/portal";
  import { Badge, Toggle, Tooltip } from "$lib/shared/components";
  import CooldownTimer from "./CooldownTimer.svelte";

  let {
    connection,
    proxyPools = undefined,
    isOAuth,
    isFirst,
    isLast,
    onMoveUp,
    onMoveDown,
    onToggleActive,
    onUpdateProxy = undefined,
    onEdit,
    onDelete,
    oneByOneStatus = null,
    autoPing = null,
  } = $props();

  let showProxyDropdown = $state(false);
  let updatingProxy = $state(false);
  let proxyDropdownRef = $state(null);
  let proxyBtnRef = $state(null);
  let proxyDropdownStyle = $state("");

  const proxyPoolMap = $derived(new Map((proxyPools || []).map((pool) => [pool.id, pool])));
  const boundProxyPoolId = $derived(connection.providerSpecificData?.proxyPoolId || null);
  const boundProxyPool = $derived(boundProxyPoolId ? proxyPoolMap.get(boundProxyPoolId) : null);
  const hasLegacyProxy = $derived(
    connection.providerSpecificData?.connectionProxyEnabled === true &&
      !!connection.providerSpecificData?.connectionProxyUrl
  );
  const hasAnyProxy = $derived(!!boundProxyPoolId || hasLegacyProxy);
  const proxyDisplayText = $derived(
    boundProxyPool
      ? `Pool: ${boundProxyPool.name}`
      : boundProxyPoolId
        ? `Pool: ${boundProxyPoolId} (inactive/missing)`
        : hasLegacyProxy
          ? `Legacy: ${connection.providerSpecificData?.connectionProxyUrl}`
          : ""
  );

  const autoPingTooltip = $derived.by(() => {
    if (!autoPing) return "";
    const activeModes = [];
    if (autoPing.reactiveOn) activeModes.push("On reset");
    if (autoPing.scheduleOn) activeModes.push(`Scheduled (${autoPing.scheduleSummary || "active"})`);
    if (activeModes.length > 0) {
      return `Auto-ping active: ${activeModes.join(" + ")}. Click to configure.`;
    }
    return autoPing.provider === "codex"
      ? "Auto-starts the next 5h Codex window after reset or on schedule. Click to configure."
      : "Auto-starts a new window on quota reset or fixed schedule. Click to configure.";
  });

  const maskedProxyUrl = $derived.by(() => {
    if (boundProxyPool?.proxyUrl || connection.providerSpecificData?.connectionProxyUrl) {
      const rawProxyUrl = boundProxyPool?.proxyUrl || connection.providerSpecificData?.connectionProxyUrl;
      try {
        const parsed = new URL(rawProxyUrl);
        return `${parsed.protocol}//${parsed.hostname}${parsed.port ? `:${parsed.port}` : ""}`;
      } catch {
        return rawProxyUrl;
      }
    }
    return "";
  });

  const noProxyText = $derived(
    boundProxyPool?.noProxy || connection.providerSpecificData?.connectionNoProxy || ""
  );

  const proxyBadgeVariant = $derived.by(() => {
    if (boundProxyPool?.isActive === true) {
      return "success";
    } else if (boundProxyPoolId || hasLegacyProxy) {
      return "error";
    }
    return "default";
  });

  // Render via portal + fixed positioning so ancestor overflow (scrollable
  // connections list) can't clip the dropdown
  const toggleProxyDropdown = () => {
    if (showProxyDropdown) {
      showProxyDropdown = false;
      return;
    }
    const rect = proxyBtnRef?.getBoundingClientRect();
    if (!rect) {
      proxyDropdownStyle = "";
      showProxyDropdown = true;
      return;
    }
    const estimatedHeight = ((proxyPools?.length || 0) + 1) * 34 + 8;
    const spaceBelow = window.innerHeight - rect.bottom;
    const flipUp = spaceBelow < estimatedHeight && rect.top > spaceBelow;
    const rightPx = window.innerWidth - rect.right;
    if (flipUp) {
      proxyDropdownStyle = `position: fixed; right: ${rightPx}px; bottom: ${window.innerHeight - rect.top + 4}px; max-height: ${Math.max(rect.top - 8, 120)}px;`;
    } else {
      proxyDropdownStyle = `position: fixed; right: ${rightPx}px; top: ${rect.bottom + 4}px; max-height: ${Math.max(spaceBelow - 8, 120)}px;`;
    }
    showProxyDropdown = true;
  };

  // Close dropdown when clicking outside, scrolling, or resizing
  $effect(() => {
    if (!showProxyDropdown) return;
    const handleClick = (e) => {
      if (
        proxyDropdownRef?.contains(e.target) ||
        proxyBtnRef?.contains(e.target)
      ) return;
      showProxyDropdown = false;
    };
    const close = () => {
      showProxyDropdown = false;
    };
    document.addEventListener("mousedown", handleClick);
    window.addEventListener("resize", close);
    document.addEventListener("scroll", close, true);
    return () => {
      document.removeEventListener("mousedown", handleClick);
      window.removeEventListener("resize", close);
      document.removeEventListener("scroll", close, true);
    };
  });

  const handleSelectProxy = async (poolId) => {
    updatingProxy = true;
    try {
      await onUpdateProxy(poolId === "__none__" ? null : poolId);
    } finally {
      updatingProxy = false;
      showProxyDropdown = false;
    }
  };

  const rowAuthType = $derived(connection.authType || (isOAuth ? "oauth" : "apikey"));
  const isOAuthConnection = $derived(rowAuthType === "oauth");
  const isCookieConnection = $derived(rowAuthType === "cookie");
  const isLeaseConnection = $derived(rowAuthType === "mcode-lease");
  const authIcon = $derived(
    isLeaseConnection ? "desktop_windows" : isCookieConnection ? "cookie" : isOAuthConnection ? "lock" : "key"
  );
  const authLabel = $derived(
    isLeaseConnection ? "Desktop Lease" : isOAuthConnection ? "OAuth" : isCookieConnection ? "Cookie" : "API Key"
  );
  const displayName = $derived(
    connection.name?.trim() ||
      connection.email?.trim() ||
      connection.displayName?.trim() ||
      (isLeaseConnection ? "Desktop Lease" : isOAuthConnection ? "OAuth Account" : isCookieConnection ? "Cookie Account" : "API Key")
  );
  const secondaryDisplayName = $derived(
    connection.name?.trim() && connection.email?.trim() && connection.name.trim() !== connection.email.trim()
      ? connection.email.trim()
      : connection.name?.trim() && connection.displayName?.trim() && connection.name.trim() !== connection.displayName.trim()
        ? connection.displayName.trim()
        : null
  );

  let isCooldown = $state(false);

  // Get earliest model lock timestamp (effect handles the Date.now() comparison)
  const modelLockUntil = $derived(
    Object.entries(connection)
      .filter(([k]) => k.startsWith("modelLock_"))
      .map(([, v]) => v)
      .filter((v) => !!v)
      .sort()[0] || null
  );

  $effect(() => {
    const lockUntil = modelLockUntil;
    const conn = untrack(() => connection);
    const checkCooldown = () => {
      const until =
        Object.entries(conn)
          .filter(([k]) => k.startsWith("modelLock_"))
          .map(([, v]) => v)
          .filter((v) => v && new Date(v).getTime() > Date.now())
          .sort()[0] || null;
      isCooldown = !!until;
    };

    checkCooldown();
    const interval = lockUntil ? setInterval(checkCooldown, 1000) : null;
    return () => {
      if (interval) clearInterval(interval);
    };
  });

  // Determine effective status (override unavailable if cooldown expired)
  const effectiveStatus = $derived(
    connection.testStatus === "unavailable" && !isCooldown
      ? "active" // Cooldown expired → treat as active
      : connection.testStatus
  );

  const statusVariant = $derived(getConnectionStatusVariant(connection.isActive, effectiveStatus));

  const oneByOneVariant = $derived.by(() => {
    if (!oneByOneStatus) return "default";
    if (oneByOneStatus.state === "success") return "success";
    if (oneByOneStatus.state === "failed") return "error";
    if (oneByOneStatus.state === "testing") return "primary";
    return "default";
  });

  const oneByOneLabel = $derived.by(() => {
    if (!oneByOneStatus) return null;
    if (oneByOneStatus.state === "queued") return "queued";
    if (oneByOneStatus.state === "testing") return "testing";
    if (oneByOneStatus.state === "success") return "success";
    if (oneByOneStatus.state === "failed") return oneByOneStatus.error ? `failed: ${oneByOneStatus.error}` : "failed";
    return null;
  });

  const actionCount = $derived(2 + ((proxyPools || []).length > 0 ? 1 : 0) + (autoPing ? 1 : 0));
</script>

<div class={`group relative flex min-w-0 flex-col gap-3 rounded-lg p-2 transition-colors hover:bg-black/[0.02] dark:hover:bg-white/[0.02] sm:flex-row sm:items-center sm:justify-between ${connection.isActive === false ? "opacity-60" : ""}`}>
  <div class="flex min-w-0 flex-1 items-start gap-2 pr-12 sm:items-center sm:gap-3 sm:pr-0">
    <!-- Priority arrows -->
    <div class="flex shrink-0 flex-col">
      <button
        onclick={onMoveUp}
        disabled={isFirst}
        class={`p-0.5 rounded ${isFirst ? "text-text-muted/30 cursor-not-allowed" : "hover:bg-sidebar text-text-muted hover:text-primary"}`}
      >
        <span class="material-symbols-outlined text-sm">keyboard_arrow_up</span>
      </button>
      <button
        onclick={onMoveDown}
        disabled={isLast}
        class={`p-0.5 rounded ${isLast ? "text-text-muted/30 cursor-not-allowed" : "hover:bg-sidebar text-text-muted hover:text-primary"}`}
      >
        <span class="material-symbols-outlined text-sm">keyboard_arrow_down</span>
      </button>
    </div>
    <span class="material-symbols-outlined shrink-0 text-base text-text-muted">
      {authIcon}
    </span>
    <div class="flex-1 min-w-0">
      <p class="text-sm font-medium truncate">{displayName}</p>
      {#if secondaryDisplayName}
        <p class="text-xs text-text-muted truncate">{secondaryDisplayName}</p>
      {/if}
      <div class="mt-1 flex min-w-0 flex-wrap items-center gap-1.5 sm:gap-2">
        <Badge variant={statusVariant} size="sm" dot>
          {connection.isActive === false ? "disabled" : (effectiveStatus || "Unknown")}
        </Badge>
        <Badge variant="default" size="sm">
          {authLabel}
        </Badge>
        {#if hasAnyProxy}
          <Badge variant={proxyBadgeVariant} size="sm">
            Proxy
          </Badge>
        {/if}
        {#if isCooldown && connection.isActive !== false}
          <CooldownTimer until={modelLockUntil} />
        {/if}
        {#if connection.lastError && connection.isActive !== false}
          <span class="max-w-full truncate text-xs text-red-500 sm:max-w-[300px]" title={connection.lastError}>
            {connection.lastError}
          </span>
        {/if}
        <span class="text-xs text-text-muted">#{connection.priority}</span>
        {#if connection.globalPriority}
          <span class="text-xs text-text-muted">Auto: {connection.globalPriority}</span>
        {/if}
        {#if oneByOneLabel}
          <Badge variant={oneByOneVariant} size="sm">
            {oneByOneLabel}
          </Badge>
        {/if}
      </div>
      {#if hasAnyProxy}
        <div class="mt-1 flex items-center gap-2 flex-wrap">
          <span class="max-w-full truncate text-[11px] text-text-muted sm:max-w-[420px]" title={proxyDisplayText}>
            {proxyDisplayText}
          </span>
          {#if maskedProxyUrl}
            <code class="max-w-full truncate rounded bg-black/5 px-1 py-0.5 font-mono text-[10px] text-text-muted dark:bg-white/5 sm:max-w-[260px]">
              {maskedProxyUrl}
            </code>
          {/if}
          {#if noProxyText}
            <span class="max-w-full truncate text-[11px] text-text-muted sm:max-w-[320px]" title={noProxyText}>
              no_proxy: {noProxyText}
            </span>
          {/if}
        </div>
      {/if}
    </div>
  </div>
  <div class="flex w-full items-center gap-2 sm:w-auto sm:justify-end">
    <div class={`grid flex-1 gap-1 sm:flex sm:flex-none ${actionCount === 4 ? "grid-cols-4" : actionCount === 3 ? "grid-cols-3" : "grid-cols-2"}`}>
      <!-- Proxy button with inline dropdown -->
      {#if (proxyPools || []).length > 0}
        <div>
          <button
            bind:this={proxyBtnRef}
            type="button"
            aria-expanded={showProxyDropdown}
            aria-haspopup="menu"
            aria-controls="row-proxy-menu"
            onclick={toggleProxyDropdown}
            class={`flex w-full flex-col items-center rounded px-1.5 py-1 transition-colors hover:bg-black/5 dark:hover:bg-white/5 ${hasAnyProxy ? "text-primary" : "text-text-muted hover:text-primary"}`}
            disabled={updatingProxy}
          >
            <span class="material-symbols-outlined text-[18px]">
              {updatingProxy ? "progress_activity" : "lan"}
            </span>
            <span class="text-[10px] leading-tight whitespace-nowrap">Proxy</span>
          </button>
          {#if showProxyDropdown}
            <div
              use:portal
              bind:this={proxyDropdownRef}
              style={proxyDropdownStyle}
              id="row-proxy-menu"
              role="menu"
              class="z-50 max-w-[78vw] min-w-[160px] overflow-y-auto rounded-[16px] lg-menu p-1.5"
            >
              <button
                type="button"
                role="menuitem"
                onclick={() => handleSelectProxy("__none__")}
                class={`w-full text-left px-3 py-1.5 text-sm hover:bg-black/5 dark:hover:bg-white/5 ${!boundProxyPoolId ? "text-primary font-medium" : "text-text-main"}`}
              >
                None
              </button>
              {#each proxyPools || [] as pool (pool.id)}
                <button
                  onclick={() => handleSelectProxy(pool.id)}
                  class={`w-full text-left px-3 py-1.5 text-sm hover:bg-black/5 dark:hover:bg-white/5 ${boundProxyPoolId === pool.id ? "text-primary font-medium" : "text-text-main"}`}
                >
                  {pool.name}
                </button>
              {/each}
            </div>
          {/if}
        </div>
      {/if}
      {#if autoPing}
        <Tooltip text={autoPingTooltip}>
          <button
            onclick={autoPing.onConfigure}
            class={`flex w-full flex-col items-center rounded px-1.5 py-1 transition-colors hover:bg-black/5 dark:hover:bg-white/5 ${autoPing.isActive ? "text-primary" : "text-text-muted hover:text-primary"}`}
          >
            <span class="material-symbols-outlined text-[18px]">bolt</span>
            <span class="text-[10px] leading-tight whitespace-nowrap">Auto-ping</span>
          </button>
        </Tooltip>
      {/if}
      <button onclick={onEdit} class="flex flex-col items-center rounded px-1.5 py-1 text-text-muted hover:bg-black/5 hover:text-primary dark:hover:bg-white/5">
        <span class="material-symbols-outlined text-[18px]">edit</span>
        <span class="text-[10px] leading-tight whitespace-nowrap">Edit</span>
      </button>
      <button onclick={onDelete} class="flex flex-col items-center rounded px-1.5 py-1 text-red-500 hover:bg-red-500/10">
        <span class="material-symbols-outlined text-[18px]">delete</span>
        <span class="text-[10px] leading-tight whitespace-nowrap">Delete</span>
      </button>
    </div>
    <Toggle
      size="sm"
      checked={connection.isActive ?? true}
      onChange={onToggleActive}
      title={(connection.isActive ?? true) ? "Disable connection" : "Enable connection"}
      class="absolute right-2 top-3 sm:static"
    />
  </div>
</div>
