<script>
  import { untrack } from "svelte";
  import { Card, Button, Toggle, EditConnectionModal, ConfirmModal } from "$lib/shared/components";
  import WebLoginButton from "./WebLoginButton.svelte";
  import ConnectionRow from "./ConnectionsCardConnectionRow.svelte";
  import AddApiKeyModal from "./ConnectionsCardAddApiKeyModal.svelte";

  // Self-contained card: fetches, displays and manages all connections for a provider.
  let { providerId, isOAuth = false, loginProviderId = null } = $props();

  let connections = $state([]);
  let proxyPools = $state([]);
  let loading = $state(true);
  let showAddModal = $state(false);
  let showEditModal = $state(false);
  let selectedConnection = $state(null);
  let providerStrategy = $state(null);
  let providerStickyLimit = $state("1");
  let confirmState = $state(null);

  const fetch_ = async () => {
    try {
      const [connRes, proxyRes, settingsRes] = await Promise.all([
        fetch("/api/providers", { cache: "no-store" }),
        fetch("/api/proxy-pools?isActive=true", { cache: "no-store" }),
        fetch("/api/settings", { cache: "no-store" }),
      ]);
      const connData = await connRes.json();
      const proxyData = await proxyRes.json();
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};
      if (connRes.ok) connections = (connData.connections || []).filter((c) => c.provider === providerId);
      if (proxyRes.ok) proxyPools = proxyData.proxyPools || [];
      const override = (settingsData.providerStrategies || {})[providerId] || {};
      providerStrategy = override.fallbackStrategy || null;
      providerStickyLimit = override.stickyRoundRobinLimit != null ? String(override.stickyRoundRobinLimit) : "1";
    } catch (e) { console.log("ConnectionsCard fetch error:", e); }
    finally { loading = false; }
  };

  $effect(() => {
    const _pid = providerId;
    void _pid;
    untrack(() => {
      fetch_();
    });
  });

  const saveStrategy = async (strategy, stickyLimit) => {
    try {
      const res = await fetch("/api/settings", { cache: "no-store" });
      const data = res.ok ? await res.json() : {};
      const current = data.providerStrategies || {};
      const override = {};
      if (strategy) override.fallbackStrategy = strategy;
      if (strategy === "round-robin" && stickyLimit !== "") override.stickyRoundRobinLimit = Number(stickyLimit) || 3;
      const updated = { ...current };
      if (Object.keys(override).length === 0) delete updated[providerId];
      else updated[providerId] = override;
      await fetch("/api/settings", { method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ providerStrategies: updated }) });
    } catch (e) { console.log("saveStrategy error:", e); }
  };

  const handleSwapPriority = async (i1, i2) => {
    const next = [...connections];
    [next[i1], next[i2]] = [next[i2], next[i1]];
    connections = next;
    try {
      await Promise.all([
        fetch(`/api/providers/${next[i1].id}`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ priority: i1 }) }),
        fetch(`/api/providers/${next[i2].id}`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ priority: i2 }) }),
      ]);
    } catch { await fetch_(); }
  };

  const handleDelete = async (id) => {
    confirmState = {
      title: "Delete Connection",
      message: "Delete this connection?",
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(`/api/providers/${id}`, { method: "DELETE" });
          if (res.ok) connections = connections.filter((c) => c.id !== id);
        } catch (e) { console.log("delete error:", e); }
      },
    };
  };

  const handleToggleActive = async (id, isActive) => {
    try {
      const res = await fetch(`/api/providers/${id}`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ isActive }) });
      if (res.ok) connections = connections.map((c) => (c.id === id ? { ...c, isActive } : c));
    } catch (e) { console.log("toggle error:", e); }
  };

  const handleUpdateProxy = async (connId, proxyPoolId) => {
    try {
      const res = await fetch(`/api/providers/${connId}`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ proxyPoolId: proxyPoolId || null }) });
      if (res.ok) connections = connections.map((c) => (c.id === connId ? { ...c, providerSpecificData: { ...c.providerSpecificData, proxyPoolId: proxyPoolId || null } } : c));
    } catch (e) { console.log("proxy error:", e); }
  };

  const handleSaveApiKey = async (formData) => {
    try {
      const res = await fetch("/api/providers", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ provider: providerId, ...formData }) });
      if (res.ok) { await fetch_(); showAddModal = false; }
    } catch (e) { console.log("save apikey error:", e); }
  };

  const handleUpdateConnection = async (formData) => {
    try {
      const res = await fetch(`/api/providers/${selectedConnection.id}`, { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify(formData) });
      if (res.ok) { await fetch_(); showEditModal = false; }
    } catch (e) { console.log("update connection error:", e); }
  };
</script>

{#if loading}
  <Card><div class="h-20 animate-pulse bg-black/5 rounded-lg"></div></Card>
{:else}
  <Card>
    <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between mb-4">
      <h2 class="text-lg font-semibold">Connections</h2>
      <div class="flex flex-wrap items-center gap-2">
        <span class="text-xs text-text-muted font-medium">Round Robin</span>
        <Toggle
          checked={providerStrategy === "round-robin"}
          onChange={(enabled) => {
            const strategy = enabled ? "round-robin" : null;
            providerStrategy = strategy;
            if (enabled && !providerStickyLimit) providerStickyLimit = "1";
            saveStrategy(strategy, enabled ? (providerStickyLimit || "1") : providerStickyLimit);
          }}
        />
        {#if providerStrategy === "round-robin"}
          <div class="flex flex-wrap items-center gap-1.5">
            <span class="text-xs text-text-muted">Sticky:</span>
            <input
              type="number" min={1} value={providerStickyLimit}
              oninput={(e) => { providerStickyLimit = e.target.value; saveStrategy("round-robin", e.target.value); }}
              class="w-16 px-2 py-1 text-xs border border-border rounded-md bg-background focus:outline-none focus:border-primary"
            />
          </div>
        {/if}
      </div>
    </div>

    {#if connections.length === 0}
      <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <p class="text-sm text-text-muted">No connections yet</p>
        <div class="flex flex-wrap gap-2">
          {#if loginProviderId}
            <WebLoginButton providerId={loginProviderId} onConnected={fetch_} />
          {/if}
          <Button size="sm" icon="add" onClick={() => (showAddModal = true)}>Add Connection</Button>
        </div>
      </div>
    {:else}
      <div class="flex flex-col divide-y divide-black/[0.03] dark:divide-white/[0.03] max-h-[500px] overflow-y-auto pr-1">
        {#each connections as conn, idx (conn.id)}
          <ConnectionRow
            connection={conn}
            {proxyPools}
            {isOAuth}
            isFirst={idx === 0}
            isLast={idx === connections.length - 1}
            onMoveUp={() => handleSwapPriority(idx, idx - 1)}
            onMoveDown={() => handleSwapPriority(idx, idx + 1)}
            onToggleActive={(isActive) => handleToggleActive(conn.id, isActive)}
            onUpdateProxy={(poolId) => handleUpdateProxy(conn.id, poolId)}
            onEdit={() => { selectedConnection = conn; showEditModal = true; }}
            onDelete={() => handleDelete(conn.id)}
          />
        {/each}
      </div>
      <div class="mt-4 flex justify-stretch gap-2 sm:justify-start">
        <Button size="sm" icon="add" onClick={() => (showAddModal = true)}>Add</Button>
        {#if loginProviderId}
          <WebLoginButton providerId={loginProviderId} onConnected={fetch_} />
        {/if}
      </div>
    {/if}
  </Card>

  <AddApiKeyModal
    isOpen={showAddModal}
    provider={providerId}
    {proxyPools}
    onSave={handleSaveApiKey}
    onClose={() => (showAddModal = false)}
  />
  <EditConnectionModal
    isOpen={showEditModal}
    connection={selectedConnection}
    {proxyPools}
    onSave={handleUpdateConnection}
    onClose={() => (showEditModal = false)}
  />

  <!-- Confirm Modal -->
  <ConfirmModal
    isOpen={!!confirmState}
    onClose={() => (confirmState = null)}
    onConfirm={confirmState?.onConfirm}
    title={confirmState?.title || "Confirm"}
    message={confirmState?.message}
    variant="danger"
  />
{/if}
