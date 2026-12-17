<script>
  import { untrack } from "svelte";
  import { Card, Button, Badge, Input, Modal } from "$lib/shared/components";

  const DEFAULT_MITM_ROUTER_BASE = "http://localhost:20128";

  /**
   * Shared MITM infrastructure card — manages SSL cert + server start/stop.
   * DNS per-tool is handled separately in MitmToolCard.
   */
  let { apiKeys, cloudEnabled, onStatusChange } = $props();

  let status = $state(null);
  let loading = $state(false);
  let showPasswordModal = $state(false);
  let sudoPassword = $state("");
  let selectedApiKey = $state(untrack(() => apiKeys?.[0]?.key || ""));
  let pendingAction = $state(null);
  let modalError = $state(null);
  let actionError = $state(null);
  let mitmRouterBaseUrl = $state(DEFAULT_MITM_ROUTER_BASE);
  let port443Conflict = $state(null);

  const serverIsWindows = $derived(status?.isWin === true);
  const canRunWithoutPassword = $derived(
    serverIsWindows || status?.hasCachedPassword || status?.needsSudoPassword === false
  );
  const isAdmin = $derived(status?.isAdmin !== false);
  // No privilege: not admin/root AND (Win OR no cached sudo password)
  const noPrivilege = $derived(
    !isAdmin && (serverIsWindows || (!status?.hasCachedPassword && status?.needsSudoPassword !== false))
  );

  const fetchStatus = async () => {
    try {
      const res = await fetch("/api/cli-tools/antigravity-mitm");
      if (res.ok) {
        const data = await res.json();
        status = data;
        if (data.mitmRouterBaseUrl) {
          mitmRouterBaseUrl = data.mitmRouterBaseUrl;
        }
        onStatusChange?.(data);
      }
    } catch {
      status = { running: false, certExists: false, dnsStatus: {} };
    }
  };

  $effect(() => {
    onStatusChange;
    queueMicrotask(() => {
      untrack(() => fetchStatus());
    });
  });

  const handleAction = (action) => {
    actionError = null;
    // Wait for status to load before deciding whether to show sudo modal
    if (!status) return;
    if (canRunWithoutPassword) {
      doAction(action, "");
    } else {
      pendingAction = action;
      showPasswordModal = true;
      modalError = null;
    }
  };

  const doAction = async (action, password, forceKillPort443 = false) => {
    loading = true;
    actionError = null;
    try {
      let res;
      if (action === "trust-cert") {
        res = await fetch("/api/cli-tools/antigravity-mitm", {
          method: "PATCH",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ action: "trust-cert", sudoPassword: password }),
        });
      } else if (action === "start") {
        const keyToUse = selectedApiKey?.trim()
          || (apiKeys?.length > 0 ? apiKeys[0].key : null)
          || (!cloudEnabled ? "sk_9router" : null);
        res = await fetch("/api/cli-tools/antigravity-mitm", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            apiKey: keyToUse,
            sudoPassword: password,
            mitmRouterBaseUrl: mitmRouterBaseUrl.trim() || DEFAULT_MITM_ROUTER_BASE,
            forceKillPort443,
          }),
        });
      } else {
        res = await fetch("/api/cli-tools/antigravity-mitm", {
          method: "DELETE",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ sudoPassword: password }),
        });
      }
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        if (data.code === "PORT_443_BUSY" && data.portOwner) {
          showPasswordModal = false;
          port443Conflict = { owner: data.portOwner, password };
          return;
        }
        actionError = data.error || `Failed to ${action} MITM server`;
        return;
      }
      showPasswordModal = false;
      sudoPassword = "";
      port443Conflict = null;
      await fetchStatus();
    } catch (e) {
      actionError = e.message || "Network error";
    } finally {
      loading = false;
      pendingAction = null;
    }
  };

  const handleKillAndStart = () => {
    const pwd = port443Conflict?.password || "";
    doAction("start", pwd, true);
  };

  const handleConfirmPassword = () => {
    if (!sudoPassword.trim()) {
      modalError = "Sudo password is required";
      return;
    }
    doAction(pendingAction, sudoPassword);
  };

  const isRunning = $derived(status?.running);
</script>

<Card padding="sm" class="border-primary/20 bg-primary/5">
  <div class="flex flex-col gap-3">
    <!-- Header -->
    <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
      <div class="flex min-w-0 flex-wrap items-center gap-2">
        <span class="material-symbols-outlined text-primary text-[20px]">security</span>
        <span class="font-semibold text-sm text-text-main">MITM Server</span>
        {#if isRunning}
          <Badge variant="success" size="sm">Running</Badge>
        {:else}
          <Badge variant="default" size="sm">Stopped</Badge>
        {/if}
      </div>
      <div class="flex flex-wrap items-center gap-1 text-xs text-text-muted" data-i18n-skip="true">
        {#each [
          { label: "Cert", ok: status?.certExists },
          { label: "Trusted", ok: status?.certTrusted },
          { label: "Server", ok: isRunning },
        ] as { label, ok } (label)}
          <span class={`flex items-center gap-0.5 px-1.5 py-0.5 rounded ${ok ? "text-green-700" : "text-text-muted"}`}>
            <span class="material-symbols-outlined text-[12px]">
              {ok ? "check_circle" : "cancel"}
            </span>
            {label}
          </span>
        {/each}
      </div>
    </div>

    <!-- Purpose & How it works -->
    <div class="px-2 py-2 rounded-lg bg-surface/50 border border-border/50 flex flex-col gap-2">
      <p class="text-[11px] text-text-muted leading-relaxed">
        <span class="font-medium text-text-main">Purpose:</span> Use Antigravity IDE & GitHub Copilot → with ANY provider/model from 9Router
      </p>
      <p class="text-[11px] text-text-muted leading-relaxed">
        <span class="font-medium text-text-main">How it works:</span> Antigravity/Copilot IDE request → DNS redirect to localhost:443 → MITM proxy intercepts → 9Router → response to Antigravity/Copilot
      </p>
    </div>

    <!-- Base URL + API Key — same row pattern as Claude Code / cli-tools -->
    <div class="flex flex-col gap-2">
      <div class="grid gap-1 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
        <span class="text-xs font-medium text-text-muted sm:text-right">9Router Base URL</span>
        <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
        <input
          type="text"
          value={mitmRouterBaseUrl}
          oninput={(e) => (mitmRouterBaseUrl = e.currentTarget.value)}
          placeholder={DEFAULT_MITM_ROUTER_BASE}
          disabled={isRunning}
          class="h-9 flex-1 min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25 disabled:opacity-50"
        />
      </div>
      {#if !isRunning}
        <div class="grid gap-1 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
          <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
          <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
          <input
            type="text"
            list="mitm-api-keys"
            value={selectedApiKey}
            oninput={(e) => (selectedApiKey = e.currentTarget.value)}
            placeholder={cloudEnabled ? "Enter or pick API key" : "sk_9router (default)"}
            class="h-9 flex-1 min-w-0 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
          />
          {#if apiKeys?.length > 0}
            <datalist id="mitm-api-keys">
              {#each apiKeys as key (key.id)}
                <option value={key.key}>{key.name || key.key}</option>
              {/each}
            </datalist>
          {/if}
        </div>
      {/if}
    </div>

    <!-- Action buttons -->
    <div class="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center" data-i18n-skip="true">
      {#if status?.certExists && !status?.certTrusted}
        <button
          onclick={() => handleAction("trust-cert")}
          disabled={loading}
          class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-yellow-500/30 bg-yellow-500/10 px-4 py-2 text-xs font-medium text-yellow-700 transition-colors hover:bg-yellow-500/20 disabled:opacity-50 sm:w-auto sm:py-1.5"
        >
          <span class="material-symbols-outlined text-[16px]">verified_user</span>
          Trust Cert
        </button>
      {/if}
      {#if isRunning}
        <button
          onclick={() => handleAction("stop")}
          disabled={loading}
          class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-red-500/30 bg-red-500/10 px-4 py-2 text-xs font-medium text-red-500 transition-colors hover:bg-red-500/20 disabled:opacity-50 sm:w-auto sm:py-1.5"
        >
          <span class="material-symbols-outlined text-[16px]">stop_circle</span>
          Stop Server
        </button>
      {:else}
        <button
          onclick={() => handleAction("start")}
          disabled={loading || !status || (serverIsWindows && !isAdmin)}
          title={serverIsWindows && !isAdmin ? "Administrator required" : undefined}
          class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-primary/30 bg-primary/10 px-4 py-2 text-xs font-medium text-primary transition-colors hover:bg-primary/20 disabled:opacity-50 sm:w-auto sm:py-1.5"
        >
          <span class="material-symbols-outlined text-[16px]">play_circle</span>
          Start Server
        </button>
      {/if}
      {#if isRunning}
        <p class="text-xs text-text-muted">Enable DNS per tool below to activate interception</p>
      {/if}
    </div>

    <!-- Action error -->
    {#if actionError}
      <div class="flex items-start gap-2 px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-600 dark:text-red-400 border border-red-500/20">
        <span class="material-symbols-outlined text-[14px] mt-0.5 shrink-0">error</span>
        <span>{actionError}</span>
      </div>
    {/if}

    <!-- Windows admin warning -->
    {#if serverIsWindows && !isAdmin}
      <div class="flex items-center gap-2 px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-600 border border-red-500/20">
        <span class="material-symbols-outlined text-[14px]">shield_lock</span>
        <span>Administrator required — restart 9Router as Administrator to use MITM</span>
      </div>
    {/if}
  </div>
</Card>

<Modal
  isOpen={showPasswordModal}
  onClose={() => { showPasswordModal = false; sudoPassword = ""; modalError = null; }}
  title="Sudo Password Required"
  size="sm"
>
  <div class="flex flex-col gap-4">
    <div class="flex items-start gap-3 p-3 bg-amber-500/10 border border-amber-500/30 rounded-[12px]">
      <span aria-hidden="true" class="material-symbols-outlined text-amber-700 dark:text-amber-400 text-[20px]">warning</span>
      <p class="text-xs text-text-muted">Required for SSL certificate and server startup</p>
    </div>
    <Input
      label="Sudo password"
      type="password"
      autocomplete="current-password"
      placeholder="Enter sudo password"
      value={sudoPassword}
      onChange={(e) => (sudoPassword = e.target.value)}
      onkeydown={(e) => { if (e.key === "Enter" && !loading) handleConfirmPassword(); }}
    />
    {#if modalError}
      <div role="alert" class="flex items-center gap-2 px-2 py-1.5 rounded text-xs bg-red-500/10 text-red-700 dark:text-red-400">
        <span aria-hidden="true" class="material-symbols-outlined text-[14px]">error</span>
        <span>{modalError}</span>
      </div>
    {/if}
  </div>
  {#snippet footer()}
    <Button variant="ghost" size="sm" onclick={() => { showPasswordModal = false; sudoPassword = ""; modalError = null; }} disabled={loading}>
      Cancel
    </Button>
    <Button variant="primary" size="sm" onclick={handleConfirmPassword} {loading}>
      Confirm
    </Button>
  {/snippet}
</Modal>

<Modal
  isOpen={Boolean(port443Conflict)}
  onClose={() => { port443Conflict = null; loading = false; }}
  title="Port 443 Already In Use"
  size="md"
>
  <div class="flex items-start gap-3 p-3 bg-amber-500/10 border border-amber-500/30 rounded-[12px]">
    <span aria-hidden="true" class="material-symbols-outlined text-amber-700 dark:text-amber-400 text-[20px]">warning</span>
    <div class="flex flex-col gap-1 text-xs text-text-muted">
      <p>Port 443 is currently used by another process:</p>
      <p class="font-mono text-text-main" data-i18n-skip="true">
        {port443Conflict?.owner?.name} (PID {port443Conflict?.owner?.pid})
      </p>
      <p>Kill this process to start MITM Server?</p>
    </div>
  </div>
  {#snippet footer()}
    <Button variant="ghost" size="sm" onclick={() => { port443Conflict = null; loading = false; }} disabled={loading}>
      Cancel
    </Button>
    <Button variant="primary" size="sm" onclick={handleKillAndStart} {loading}>
      Kill & Start
    </Button>
  {/snippet}
</Modal>
