<script>
  import { untrack } from "svelte";
  import { getStatusVariant as getConnectionStatusVariant } from "$lib/shared/utils/connectionStatus";
  import { Badge, Toggle } from "$lib/shared/components";
  import CooldownTimer from "./ConnectionsCardCooldownTimer.svelte";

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
  } = $props();

  let showProxyDropdown = $state(false);
  let updatingProxy = $state(false);
  let isCooldown = $state(false);
  let proxyDropdownRef = $state(null);

  const proxyPoolMap = $derived(new Map((proxyPools || []).map((p) => [p.id, p])));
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

  const maskedProxyUrl = $derived.by(() => {
    const rawProxyUrl = boundProxyPool?.proxyUrl || connection.providerSpecificData?.connectionProxyUrl;
    if (!rawProxyUrl) return "";
    try {
      const p = new URL(rawProxyUrl);
      return `${p.protocol}//${p.hostname}${p.port ? `:${p.port}` : ""}`;
    } catch {
      return rawProxyUrl;
    }
  });

  const noProxyText = $derived(
    boundProxyPool?.noProxy || connection.providerSpecificData?.connectionNoProxy || ""
  );
  const proxyBadgeVariant = $derived(
    boundProxyPool?.isActive === true
      ? "success"
      : boundProxyPoolId || hasLegacyProxy
        ? "error"
        : "default"
  );

  const modelLockUntil = $derived(
    Object.entries(connection)
      .filter(([k]) => k.startsWith("modelLock_"))
      .map(([, v]) => v)
      .filter(Boolean)
      .sort()[0] || null
  );

  $effect(() => {
    const lockUntil = modelLockUntil;
    const check = () => {
      const conn = untrack(() => connection);
      const until =
        Object.entries(conn)
          .filter(([k]) => k.startsWith("modelLock_"))
          .map(([, v]) => v)
          .filter((v) => v && new Date(v).getTime() > Date.now())
          .sort()[0] || null;
      isCooldown = !!until;
    };
    check();
    const t = lockUntil ? setInterval(check, 1000) : null;
    return () => {
      if (t) clearInterval(t);
    };
  });

  $effect(() => {
    if (!showProxyDropdown) return;
    const handler = (e) => {
      if (proxyDropdownRef && !proxyDropdownRef.contains(e.target))
        showProxyDropdown = false;
    };
    document.addEventListener("mousedown", handler);
    return () => document.removeEventListener("mousedown", handler);
  });

  const effectiveStatus = $derived(
    connection.testStatus === "unavailable" && !isCooldown ? "active" : connection.testStatus
  );

  const statusVariant = $derived(getConnectionStatusVariant(connection.isActive, effectiveStatus));

  const displayName = $derived(
    isOAuth
      ? connection.name || connection.email || connection.displayName || "OAuth Account"
      : connection.name
  );

  const handleSelectProxy = async (poolId) => {
    updatingProxy = true;
    try {
      await onUpdateProxy(poolId === "__none__" ? null : poolId);
    } finally {
      updatingProxy = false;
      showProxyDropdown = false;
    }
  };
</script>

<div class={`group flex flex-col gap-3 p-2 rounded-lg sm:flex-row sm:items-center sm:justify-between hover:bg-black/[0.02] dark:hover:bg-white/[0.02] transition-colors ${connection.isActive === false ? "opacity-60" : ""}`}>
  <div class="flex w-full min-w-0 flex-1 items-start gap-3 sm:items-center">
    <div class="flex flex-col">
      <button onclick={onMoveUp} disabled={isFirst} class={`p-0.5 rounded ${isFirst ? "text-text-muted/30 cursor-not-allowed" : "hover:bg-sidebar text-text-muted hover:text-primary"}`}>
        <span class="material-symbols-outlined text-sm">keyboard_arrow_up</span>
      </button>
      <button onclick={onMoveDown} disabled={isLast} class={`p-0.5 rounded ${isLast ? "text-text-muted/30 cursor-not-allowed" : "hover:bg-sidebar text-text-muted hover:text-primary"}`}>
        <span class="material-symbols-outlined text-sm">keyboard_arrow_down</span>
      </button>
    </div>
    <span class="material-symbols-outlined text-base text-text-muted">{isOAuth ? "lock" : "key"}</span>
    <div class="flex-1 min-w-0">
      <p class="text-sm font-medium truncate">{displayName}</p>
      <div class="flex flex-wrap items-center gap-2 mt-1">
        <Badge variant={statusVariant} size="sm" dot>
          {connection.isActive === false ? "disabled" : (effectiveStatus || "Unknown")}
        </Badge>
        {#if hasAnyProxy}
          <Badge variant={proxyBadgeVariant} size="sm">Proxy</Badge>
        {/if}
        {#if isCooldown && connection.isActive !== false}
          <CooldownTimer until={modelLockUntil} />
        {/if}
        {#if connection.lastError && connection.isActive !== false}
          <span class="text-xs text-red-500 truncate max-w-[300px]" title={connection.lastError}>{connection.lastError}</span>
        {/if}
        <span class="text-xs text-text-muted">#{connection.priority}</span>
      </div>
      {#if hasAnyProxy}
        <div class="mt-1 flex flex-wrap items-center gap-2">
          <span class="text-[11px] text-text-muted truncate max-w-[420px]" title={proxyDisplayText}>{proxyDisplayText}</span>
          {#if maskedProxyUrl}
            <code class="text-[10px] font-mono bg-black/5 dark:bg-white/5 px-1 py-0.5 rounded text-text-muted">{maskedProxyUrl}</code>
          {/if}
          {#if noProxyText}
            <span class="text-[11px] text-text-muted truncate max-w-[320px]" title={noProxyText}>no_proxy: {noProxyText}</span>
          {/if}
        </div>
      {/if}
    </div>
  </div>
  <div class="flex w-full flex-wrap items-center justify-between gap-2 sm:w-auto sm:justify-end">
    <div class="flex flex-wrap gap-1">
      {#if (proxyPools || []).length > 0}
        <div class="relative" bind:this={proxyDropdownRef}>
          <button
            type="button"
            aria-expanded={showProxyDropdown}
            aria-haspopup="menu"
            aria-controls="connection-proxy-menu"
            onclick={() => (showProxyDropdown = !showProxyDropdown)}
            class={`flex flex-col items-center px-2 py-1 rounded hover:bg-black/5 dark:hover:bg-white/5 transition-colors ${hasAnyProxy ? "text-primary" : "text-text-muted hover:text-primary"}`}
            disabled={updatingProxy}
          >
            <span class="material-symbols-outlined text-[18px]">{updatingProxy ? "progress_activity" : "lan"}</span>
            <span class="text-[10px] leading-tight">Proxy</span>
          </button>
          {#if showProxyDropdown}
            <div id="connection-proxy-menu" role="menu" class="absolute right-0 top-full mt-1 z-50 lg-menu rounded-[16px] p-1.5 min-w-[160px]">
              <button type="button" role="menuitem" onclick={() => handleSelectProxy("__none__")} class={`w-full text-left px-3 py-1.5 text-sm rounded-[10px] hover:bg-black/5 dark:hover:bg-white/5 ${!boundProxyPoolId ? "text-primary font-medium" : "text-text-main"}`}>None</button>
              {#each proxyPools || [] as pool (pool.id)}
                <button type="button" role="menuitem" onclick={() => handleSelectProxy(pool.id)} class={`w-full text-left px-3 py-1.5 text-sm rounded-[10px] hover:bg-black/5 dark:hover:bg-white/5 ${boundProxyPoolId === pool.id ? "text-primary font-medium" : "text-text-main"}`}>{pool.name}</button>
              {/each}
            </div>
          {/if}
        </div>
      {/if}
      <button onclick={onEdit} class="flex flex-col items-center px-2 py-1 rounded hover:bg-black/5 dark:hover:bg-white/5 text-text-muted hover:text-primary">
        <span class="material-symbols-outlined text-[18px]">edit</span>
        <span class="text-[10px] leading-tight">Edit</span>
      </button>
      <button onclick={onDelete} class="flex flex-col items-center px-2 py-1 rounded hover:bg-red-500/10 text-red-500">
        <span class="material-symbols-outlined text-[18px]">delete</span>
        <span class="text-[10px] leading-tight">Delete</span>
      </button>
    </div>
    <Toggle size="sm" checked={connection.isActive ?? true} onChange={onToggleActive} title={(connection.isActive ?? true) ? "Disable" : "Enable"} />
  </div>
</div>
