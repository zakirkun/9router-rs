<script>
  import { onMount } from "svelte";
  import { Badge, Button, Card, CardSkeleton, Input, Modal, Toggle, ConfirmModal } from "$lib/shared/components";
  import { useNotificationStore } from "$lib/store/notificationStore";
  import { filterProxyPools, getVisibleProxyPoolSelection, updateProxyPoolSelection } from "$lib/shared/utils/proxyPoolSelection";

  function getStatusVariant(status) {
    if (status === "active") return "success";
    if (status === "error") return "error";
    return "default";
  }

  function formatDateTime(value) {
    if (!value) return "Never";
    const date = new Date(value);
    if (Number.isNaN(date.getTime())) return "Never";
    return date.toLocaleString();
  }

  function normalizeFormData(data = {}) {
    return {
      name: data.name || "",
      proxyUrl: data.proxyUrl || "",
      noProxy: data.noProxy || "",
      isActive: data.isActive !== false,
      strictProxy: data.strictProxy === true,
    };
  }

  let proxyPools = $state([]);
  let loading = $state(true);
  let showFormModal = $state(false);
  let showBatchImportModal = $state(false);
  let showVercelModal = $state(false);
  let showCloudflareModal = $state(false);
  let showDenoModal = $state(false);
  let showNetlifyModal = $state(false);
  let showRelayMenu = $state(false);
  let editingProxyPool = $state(null);
  let formData = $state(normalizeFormData());
  let batchImportText = $state("");
  let vercelForm = $state({ vercelToken: "", projectName: "vercel-relay" });
  let cloudflareForm = $state({ accountId: "", apiToken: "", projectName: "cloudflare-relay" });
  let denoForm = $state({ denoToken: "", orgDomain: "", projectName: "" });
  let netlifyForm = $state({ netlifyToken: "", projectName: "netlify-relay" });
  let saving = $state(false);
  let importing = $state(false);
  let deploying = $state(false);
  let testingId = $state(null);
  let selectedPoolIds = $state([]);
  let statusFilter = $state("all");
  let healthChecking = $state(false);
  let healthProgress = $state({ current: 0, total: 0 });
  let bulkBusy = $state(false);
  let confirmState = $state(null);
  let relayMenuEl = $state(null);
  let selectionAnchorId = null;

  const notify = useNotificationStore();

  const visiblePools = $derived(filterProxyPools(proxyPools, statusFilter));
  const selectedIds = $derived(getVisibleProxyPoolSelection(visiblePools, selectedPoolIds));
  const allSelected = $derived(visiblePools.length > 0 && selectedIds.length === visiblePools.length);
  const activeCount = $derived(proxyPools.filter((pool) => pool.isActive === true).length);

  $effect(() => {
    if (!showRelayMenu) return;
    function handleClickOutside(e) {
      if (relayMenuEl && !relayMenuEl.contains(e.target)) {
        showRelayMenu = false;
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  });

  async function fetchProxyPools() {
    try {
      const res = await fetch("/api/proxy-pools?includeUsage=true", { cache: "no-store" });
      const data = await res.json();
      if (res.ok) {
        proxyPools = data.proxyPools || [];
        selectedPoolIds = selectedPoolIds.filter((id) => proxyPools.some((p) => p.id === id));
      }
    } catch (error) {
      console.log("Error fetching proxy pools:", error);
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    fetchProxyPools();
  });

  function resetForm() {
    editingProxyPool = null;
    formData = normalizeFormData();
  }

  function openCreateModal() {
    resetForm();
    showFormModal = true;
  }

  function openEditModal(proxyPool) {
    editingProxyPool = proxyPool;
    formData = normalizeFormData(proxyPool);
    showFormModal = true;
  }

  function closeFormModal() {
    showFormModal = false;
    resetForm();
  }

  async function handleSave() {
    const payload = {
      name: formData.name.trim(),
      proxyUrl: formData.proxyUrl.trim(),
      noProxy: formData.noProxy.trim(),
      isActive: formData.isActive === true,
      strictProxy: formData.strictProxy === true,
    };

    if (!payload.name || !payload.proxyUrl) return;

    saving = true;
    try {
      const isEdit = !!editingProxyPool;
      const res = await fetch(isEdit ? `/api/proxy-pools/${editingProxyPool.id}` : "/api/proxy-pools", {
        method: isEdit ? "PUT" : "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });

      if (res.ok) {
        await fetchProxyPools();
        closeFormModal();
        notify.success(isEdit ? "Proxy pool updated" : "Proxy pool created");
      } else {
        const data = await res.json();
        notify.error(data.error || "Failed to save proxy pool");
      }
    } catch (error) {
      console.log("Error saving proxy pool:", error);
    } finally {
      saving = false;
    }
  }

  async function handleDelete(proxyPool) {
    confirmState = {
      title: "Delete Proxy Pool",
      message: `Delete proxy pool "${proxyPool.name}"?`,
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(`/api/proxy-pools/${proxyPool.id}`, { method: "DELETE" });
          if (res.ok) {
            proxyPools = proxyPools.filter((item) => item.id !== proxyPool.id);
            selectedPoolIds = selectedPoolIds.filter((id) => id !== proxyPool.id);
            notify.success("Proxy pool deleted");
            return;
          }

          const data = await res.json();
          if (res.status === 409) {
            notify.warning(`Cannot delete: ${data.boundConnectionCount || 0} connection(s) are still using this pool.`);
          } else {
            notify.error(data.error || "Failed to delete proxy pool");
          }
        } catch (error) {
          console.log("Error deleting proxy pool:", error);
          notify.error("Failed to delete proxy pool");
        }
      },
    };
  }

  async function handleTest(proxyPoolId) {
    testingId = proxyPoolId;
    try {
      const res = await fetch(`/api/proxy-pools/${proxyPoolId}/test`, { method: "POST" });
      const data = await res.json();

      if (!res.ok) {
        notify.error(data.error || "Failed to test proxy");
        return;
      }

      await fetchProxyPools();
      notify.success(data.ok ? "Proxy test passed" : "Proxy test failed");
    } catch (error) {
      console.log("Error testing proxy pool:", error);
      notify.error("Failed to test proxy");
    } finally {
      testingId = null;
    }
  }

  async function handleToggleActive(pool) {
    const next = !pool.isActive;
    proxyPools = proxyPools.map((p) => (p.id === pool.id ? { ...p, isActive: next } : p));
    try {
      const res = await fetch(`/api/proxy-pools/${pool.id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ isActive: next }),
      });
      if (!res.ok) {
        proxyPools = proxyPools.map((p) => (p.id === pool.id ? { ...p, isActive: pool.isActive } : p));
        notify.error("Failed to update active state");
      }
    } catch (error) {
      console.log("Error toggling active:", error);
      proxyPools = proxyPools.map((p) => (p.id === pool.id ? { ...p, isActive: pool.isActive } : p));
    }
  }

  function toggleSelect(id, checked, shiftKey) {
    const anchorId = selectionAnchorId;
    selectedPoolIds = updateProxyPoolSelection(visiblePools, selectedPoolIds, { id, checked, shiftKey, anchorId });
    selectionAnchorId = id;
  }

  function toggleSelectAll() {
    selectedPoolIds = allSelected ? [] : visiblePools.map((pool) => pool.id);
    selectionAnchorId = null;
  }

  function clearSelection() {
    selectedPoolIds = [];
    selectionAnchorId = null;
  }

  async function bulkSetActive(isActive) {
    const targets = selectedIds.length > 0 ? selectedIds : visiblePools.map((p) => p.id);
    if (targets.length === 0) return;
    bulkBusy = true;
    try {
      let ok = 0;
      let failed = 0;
      for (const id of targets) {
        try {
          const res = await fetch(`/api/proxy-pools/${id}`, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ isActive }),
          });
          if (res.ok) ok += 1;
          else failed += 1;
        } catch {
          failed += 1;
        }
      }
      await fetchProxyPools();
      notify.success(`${isActive ? "Activated" : "Deactivated"} ${ok}${failed ? `, failed ${failed}` : ""}`);
    } finally {
      bulkBusy = false;
    }
  }

  async function bulkDelete() {
    if (selectedIds.length === 0) return;
    const snapshotIds = [...selectedIds];
    confirmState = {
      title: "Delete Proxy Pools",
      message: `Delete ${selectedIds.length} proxy pool(s)?`,
      onConfirm: async () => {
        // A pending test can change a pool's status while confirmation is open.
        const targets = getVisibleProxyPoolSelection(visiblePools, snapshotIds);
        confirmState = null;
        bulkBusy = true;
        try {
          let ok = 0;
          let blocked = 0;
          let failed = 0;
          for (const id of targets) {
            try {
              const res = await fetch(`/api/proxy-pools/${id}`, { method: "DELETE" });
              if (res.ok) ok += 1;
              else if (res.status === 409) blocked += 1;
              else failed += 1;
            } catch {
              failed += 1;
            }
          }
          await fetchProxyPools();
          clearSelection();
          notify.success(`Deleted ${ok}${blocked ? `, ${blocked} bound` : ""}${failed ? `, ${failed} failed` : ""}`);
        } finally {
          bulkBusy = false;
        }
      },
    };
  }

  async function handleHealthCheck() {
    const targets = selectedIds.length > 0
      ? visiblePools.filter((p) => selectedIds.includes(p.id))
      : visiblePools;
    if (targets.length === 0) return;
    healthChecking = true;
    healthProgress = { current: 0, total: targets.length };
    let alive = 0;
    const deadIds = [];
    let done = 0;
    const CONCURRENCY = 10;
    const queue = [...targets];

    const worker = async () => {
      while (queue.length > 0) {
        const pool = queue.shift();
        if (!pool) break;
        try {
          const res = await fetch(`/api/proxy-pools/${pool.id}/test`, { method: "POST" });
          const data = await res.json();
          if (res.ok && data.ok) alive += 1;
          else deadIds.push(pool.id);
        } catch {
          deadIds.push(pool.id);
        } finally {
          done += 1;
          healthProgress = { current: done, total: targets.length };
        }
      }
    };

    await Promise.all(Array.from({ length: Math.min(CONCURRENCY, targets.length) }, worker));
    await fetchProxyPools();
    healthChecking = false;
    healthProgress = { current: 0, total: 0 };

    if (deadIds.length > 0) {
      confirmState = {
        title: "Disable Dead Proxies",
        message: `Alive: ${alive}, Dead: ${deadIds.length}.\n\nDisable ${deadIds.length} dead proxies?`,
        onConfirm: async () => {
          confirmState = null;
          bulkBusy = true;
          try {
            for (const id of deadIds) {
              try {
                await fetch(`/api/proxy-pools/${id}`, {
                  method: "PUT",
                  headers: { "Content-Type": "application/json" },
                  body: JSON.stringify({ isActive: false }),
                });
              } catch {}
            }
            await fetchProxyPools();
            notify.success(`Disabled ${deadIds.length} dead proxies`);
          } finally {
            bulkBusy = false;
          }
        },
      };
    } else {
      notify.success(`Health check done. Alive: ${alive}, Dead: ${deadIds.length}`);
    }
  }

  function openBatchImportModal() {
    batchImportText = "";
    showBatchImportModal = true;
  }

  function closeBatchImportModal() {
    if (importing) return;
    showBatchImportModal = false;
  }

  function openVercelModal() {
    vercelForm = { vercelToken: "", projectName: "vercel-relay" };
    showVercelModal = true;
  }

  function closeVercelModal() {
    if (deploying) return;
    showVercelModal = false;
  }

  function openCloudflareModal() {
    cloudflareForm = { accountId: "", apiToken: "", projectName: "cloudflare-relay" };
    showCloudflareModal = true;
  }

  function closeCloudflareModal() {
    if (deploying) return;
    showCloudflareModal = false;
  }

  function openDenoModal() {
    denoForm = { denoToken: "", orgDomain: "", projectName: "" };
    showDenoModal = true;
  }

  function closeDenoModal() {
    if (deploying) return;
    showDenoModal = false;
  }

  function openNetlifyModal() {
    netlifyForm = { netlifyToken: "", projectName: "netlify-relay" };
    showNetlifyModal = true;
  }

  function closeNetlifyModal() {
    if (deploying) return;
    showNetlifyModal = false;
  }

  async function handleVercelDeploy() {
    if (!vercelForm.vercelToken.trim()) return;
    deploying = true;
    try {
      const res = await fetch("/api/proxy-pools/vercel-deploy", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(vercelForm),
      });
      const data = await res.json();
      if (res.ok) {
        await fetchProxyPools();
        deploying = false;
        showVercelModal = false;
        notify.success(`Deployed: ${data.deployUrl}`);
      } else {
        notify.error(data.error || "Deploy failed");
      }
    } catch (error) {
      console.log("Error deploying Vercel relay:", error);
      notify.error("Deploy failed");
    } finally {
      deploying = false;
    }
  }

  async function handleCloudflareDeploy() {
    if (!cloudflareForm.accountId.trim() || !cloudflareForm.apiToken.trim()) return;
    deploying = true;
    try {
      const res = await fetch("/api/proxy-pools/cloudflare-deploy", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(cloudflareForm),
      });
      const data = await res.json();
      if (res.ok) {
        await fetchProxyPools();
        deploying = false;
        showCloudflareModal = false;
        notify.success(`Deployed: ${data.deployUrl}`);
      } else {
        notify.error(data.error || "Deploy failed");
      }
    } catch (error) {
      console.log("Error deploying Cloudflare relay:", error);
      notify.error("Deploy failed");
    } finally {
      deploying = false;
    }
  }

  async function handleDenoDeploy() {
    if (!denoForm.denoToken.trim()) return;
    deploying = true;
    try {
      const res = await fetch("/api/proxy-pools/deno-deploy", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(denoForm),
      });
      const data = await res.json();
      if (res.ok) {
        await fetchProxyPools();
        deploying = false;
        showDenoModal = false;
        notify.success(`Deployed: ${data.deployUrl}`);
      } else {
        notify.error(data.error || "Deploy failed");
      }
    } catch (error) {
      console.log("Error deploying Deno relay:", error);
      notify.error("Deploy failed");
    } finally {
      deploying = false;
    }
  }

  async function handleNetlifyDeploy() {
    if (!netlifyForm.netlifyToken.trim()) return;
    deploying = true;
    try {
      const res = await fetch("/api/proxy-pools/netlify-deploy", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(netlifyForm),
      });
      const data = await res.json();
      if (res.ok) {
        await fetchProxyPools();
        deploying = false;
        showNetlifyModal = false;
        notify.success(`Deployed: ${data.deployUrl}`);
      } else {
        notify.error(data.error || "Deploy failed");
      }
    } catch (error) {
      console.log("Error deploying Netlify relay:", error);
      notify.error("Deploy failed");
    } finally {
      deploying = false;
    }
  }

  function parseProxyLine(line) {
    const trimmed = line.trim();
    if (!trimmed) return null;

    if (trimmed.includes("://")) {
      const parsed = new URL(trimmed);
      const hostLabel = parsed.port ? `${parsed.hostname}:${parsed.port}` : parsed.hostname;
      return {
        proxyUrl: parsed.toString(),
        name: `Imported ${hostLabel}`,
      };
    }

    const parts = trimmed.split(":");
    if (parts.length === 4) {
      const [host, port, username, password] = parts;
      if (!host || !port || !username || !password) {
        throw new Error("Invalid host:port:user:pass format");
      }

      const proxyUrl = `http://${encodeURIComponent(username)}:${encodeURIComponent(password)}@${host}:${port}`;
      const parsed = new URL(proxyUrl);
      return {
        proxyUrl: parsed.toString(),
        name: `Imported ${host}:${port}`,
      };
    }

    throw new Error("Unsupported format");
  }

  async function handleBatchImport() {
    const lines = batchImportText
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean);

    if (lines.length === 0) {
      notify.warning("Please paste at least one proxy line.");
      return;
    }

    const parsedEntries = [];
    const invalidLines = [];

    lines.forEach((line, index) => {
      try {
        const parsed = parseProxyLine(line);
        if (parsed) {
          parsedEntries.push({
            ...parsed,
            lineNumber: index + 1,
          });
        }
      } catch (error) {
        invalidLines.push(`Line ${index + 1}: ${error.message}`);
      }
    });

    if (invalidLines.length > 0) {
      notify.error(`Invalid proxy format:\n${invalidLines.join("\n")}`);
      return;
    }

    importing = true;
    try {
      const existingKeys = new Set(
        proxyPools.map((pool) => `${(pool.proxyUrl || "").trim()}|||${(pool.noProxy || "").trim()}`)
      );

      let created = 0;
      let skipped = 0;
      let failed = 0;

      for (const entry of parsedEntries) {
        const dedupeKey = `${entry.proxyUrl}|||`;
        if (existingKeys.has(dedupeKey)) {
          skipped += 1;
          continue;
        }

        const res = await fetch("/api/proxy-pools", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name: entry.name,
            proxyUrl: entry.proxyUrl,
            noProxy: "",
            isActive: true,
          }),
        });

        if (res.ok) {
          created += 1;
          existingKeys.add(dedupeKey);
        } else {
          failed += 1;
        }
      }

      await fetchProxyPools();
      showBatchImportModal = false;
      notify.success(`Batch import completed: Created ${created}, Skipped ${skipped}, Failed ${failed}`);
    } catch (error) {
      console.log("Error batch importing proxies:", error);
      notify.error("Batch import failed");
    } finally {
      importing = false;
    }
  }
</script>

{#if loading}
  <div class="mx-auto flex w-full max-w-5xl flex-col gap-4 px-1 sm:gap-6 sm:px-0">
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else}
  <div class="mx-auto flex w-full max-w-5xl flex-col gap-4 px-1 sm:gap-6 sm:px-0">
    <div class="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
      <div class="min-w-0">
        <h1 class="text-xl font-semibold sm:text-2xl">Proxy Pools</h1>
      </div>

      <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
        <div class="relative" bind:this={relayMenuEl}>
          <Button
            size="sm"
            variant="secondary"
            icon="rocket_launch"
            aria-expanded={showRelayMenu}
            aria-haspopup="menu"
            aria-controls="relay-menu"
            onClick={() => (showRelayMenu = !showRelayMenu)}
          >
            Deploy Relay
            <span class="material-symbols-outlined ml-1 text-[18px]">
              {showRelayMenu ? "expand_less" : "expand_more"}
            </span>
          </Button>

          {#if showRelayMenu}
            <div id="relay-menu" role="menu" aria-label="Deploy relay" class="absolute left-0 top-full z-50 mt-1 w-48 rounded-[16px] lg-menu p-1.5 sm:left-auto sm:right-0">
              <button
                type="button"
                role="menuitem"
                onclick={() => {
                  openCloudflareModal();
                  showRelayMenu = false;
                }}
                class="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-sm text-text-main transition-colors hover:bg-black/5 dark:hover:bg-white/5"
              >
                <span class="material-symbols-outlined text-[20px] text-orange-500">cloud</span>
                Cloudflare Relay
              </button>
              <button
                type="button"
                onclick={() => {
                  openVercelModal();
                  showRelayMenu = false;
                }}
                class="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-sm text-text-main transition-colors hover:bg-black/5 dark:hover:bg-white/5"
              >
                <span class="material-symbols-outlined text-[20px] text-blue-500">cloud_upload</span>
                Vercel Relay
              </button>
              <button
                type="button"
                onclick={() => {
                  openDenoModal();
                  showRelayMenu = false;
                }}
                class="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-sm text-text-main transition-colors hover:bg-black/5 dark:hover:bg-white/5"
              >
                <span class="material-symbols-outlined text-[20px] text-green-500">terminal</span>
                Deno Relay
              </button>
              <button
                type="button"
                onclick={() => {
                  openNetlifyModal();
                  showRelayMenu = false;
                }}
                class="flex w-full items-center gap-2 rounded-lg px-3 py-2 text-sm text-text-main transition-colors hover:bg-black/5 dark:hover:bg-white/5"
              >
                <span class="material-symbols-outlined text-[20px] text-teal-500">deployed_code</span>
                Netlify Relay
              </button>
            </div>
          {/if}
        </div>

        <Button size="sm" variant="secondary" icon="upload" onClick={openBatchImportModal}>
          Batch Import
        </Button>
        <Button size="sm" icon="add" onClick={openCreateModal}>Add Proxy Pool</Button>
      </div>
    </div>

    <Card>
      <div class="mb-4 flex flex-wrap items-center gap-2">
        <label class="flex items-center gap-2 text-xs text-text-muted">
          Status
          <select
            id="proxy-pool-status-filter"
            value={statusFilter}
            disabled={bulkBusy || healthChecking}
            onchange={(event) => {
              statusFilter = event.target.value;
              clearSelection();
            }}
            class="rounded-lg border border-border bg-background px-2 py-1.5 text-sm text-text-main"
          >
            <option value="all">All</option>
            <option value="enabled">Enabled</option>
            <option value="disabled">Disabled</option>
          </select>
        </label>
        {#if visiblePools.length > 0}
          <label class="flex items-center gap-1.5 text-xs text-text-muted cursor-pointer">
            <input
              type="checkbox"
              checked={allSelected}
              onchange={toggleSelectAll}
              disabled={bulkBusy || healthChecking}
              class="size-4 rounded border-black/20 dark:border-white/20"
            />
            {allSelected ? "Unselect visible" : "Select all visible"}
          </label>
        {/if}
        <Badge variant="default">Total: {proxyPools.length}</Badge>
        <Badge variant="success">Active: {activeCount}</Badge>
        <span class="text-xs text-text-muted">Showing {visiblePools.length} · Shift+click to select a range</span>
      </div>

      {#if selectedIds.length > 0 || healthChecking}
        <div class="mb-4 flex flex-wrap items-center gap-2 rounded-lg border border-brand-500/30 bg-brand-500/5 px-3 py-2">
          <span class="material-symbols-outlined text-[18px] text-primary">checklist</span>
          <span class="text-xs font-medium text-primary">
            {selectedIds.length > 0 ? `${selectedIds.length} selected` : "Visible pools"}
          </span>
          <div class="ml-auto flex flex-wrap items-center gap-2">
            <Button
              size="sm"
              icon={healthChecking ? "progress_activity" : "health_and_safety"}
              onClick={handleHealthCheck}
              disabled={healthChecking || bulkBusy || visiblePools.length === 0}
            >
              {healthChecking ? `Checking ${healthProgress.current}/${healthProgress.total}` : "Health Check"}
            </Button>
            {#if selectedIds.length > 0}
              <Button size="sm" variant="secondary" icon="toggle_on" onClick={() => bulkSetActive(true)} disabled={bulkBusy || healthChecking}>
                Activate
              </Button>
              <Button size="sm" variant="secondary" icon="toggle_off" onClick={() => bulkSetActive(false)} disabled={bulkBusy || healthChecking}>
                Deactivate
              </Button>
              <Button size="sm" variant="secondary" icon="delete" onClick={bulkDelete} disabled={bulkBusy || healthChecking}>
                Delete
              </Button>
              <Button size="sm" variant="ghost" onClick={clearSelection} disabled={bulkBusy || healthChecking}>
                Clear
              </Button>
            {/if}
          </div>
        </div>
      {/if}

      {#if proxyPools.length === 0}
        <div class="text-center py-10">
          <p class="text-text-main font-medium mb-1">No proxy pool entries yet</p>
          <p class="text-sm text-text-muted mb-4">
            Create a proxy pool entry, then assign it to connections.
          </p>
          <Button icon="add" onClick={openCreateModal}>Add Proxy Pool</Button>
        </div>
      {:else if visiblePools.length === 0}
        <p class="py-10 text-center text-sm text-text-muted">No proxy pools match this status.</p>
      {:else}
        <div class="flex flex-col divide-y divide-black/[0.04] dark:divide-white/[0.05]">
          {#each visiblePools as pool (pool.id)}
            <div class="flex flex-col gap-3 py-3 sm:flex-row sm:items-center sm:justify-between">
              <div class="flex items-start gap-3 min-w-0 flex-1">
                <input
                  type="checkbox"
                  checked={selectedIds.includes(pool.id)}
                  onclick={(event) => toggleSelect(pool.id, event.currentTarget.checked, event.shiftKey === true)}
                  disabled={bulkBusy || healthChecking}
                  aria-label={`Select ${pool.name}`}
                  class="mt-1 size-4 shrink-0 rounded border-black/20 dark:border-white/20"
                />
                <div class="min-w-0 flex-1">
                  <div class="flex items-center gap-2 flex-wrap">
                    <p class="min-w-0 max-w-full truncate text-sm font-medium sm:max-w-[18rem]">{pool.name}</p>
                    <Badge variant={getStatusVariant(pool.testStatus)} size="sm" dot>
                      {pool.testStatus || "unknown"}
                    </Badge>
                    <Badge variant={pool.isActive ? "success" : "default"} size="sm">
                      {pool.isActive ? "active" : "inactive"}
                    </Badge>
                    {#if pool.type === "vercel"}
                      <Badge variant="default" size="sm">vercel relay</Badge>
                    {/if}
                    {#if pool.type === "cloudflare"}
                      <Badge variant="default" size="sm">cloudflare relay</Badge>
                    {/if}
                    {#if pool.type === "deno"}
                      <Badge variant="default" size="sm">deno relay</Badge>
                    {/if}
                    {#if pool.type === "netlify"}
                      <Badge variant="default" size="sm">netlify relay</Badge>
                    {/if}
                    <Badge variant="default" size="sm">
                      {pool.boundConnectionCount || 0} bound
                    </Badge>
                  </div>
                  <p class="text-xs text-text-muted truncate mt-1">{pool.proxyUrl}</p>
                  {#if pool.noProxy}
                    <p class="text-xs text-text-muted truncate">No proxy: {pool.noProxy}</p>
                  {/if}
                  <p class="text-[11px] text-text-muted mt-1">
                    Last tested: {formatDateTime(pool.lastTestedAt)}
                    {pool.lastError ? ` · ${pool.lastError}` : ""}
                  </p>
                </div>
              </div>

              <div class="flex items-center justify-end gap-1">
                <Toggle
                  size="sm"
                  checked={pool.isActive === true}
                  onChange={() => handleToggleActive(pool)}
                  title={pool.isActive ? "Disable" : "Enable"}
                />
                <button
                  type="button"
                  onclick={() => handleTest(pool.id)}
                  class="p-2 rounded hover:bg-black/5 dark:hover:bg-white/5 text-text-muted hover:text-primary"
                  title="Test proxy"
                  disabled={testingId === pool.id}
                >
                  <span
                    class="material-symbols-outlined text-[18px]"
                    style:animation={testingId === pool.id ? "spin 1s linear infinite" : undefined}
                  >
                    {testingId === pool.id ? "progress_activity" : "science"}
                  </span>
                </button>
                <button
                  type="button"
                  onclick={() => openEditModal(pool)}
                  class="p-2 rounded hover:bg-black/5 dark:hover:bg-white/5 text-text-muted hover:text-primary"
                  title="Edit"
                >
                  <span class="material-symbols-outlined text-[18px]">edit</span>
                </button>
                <button
                  type="button"
                  onclick={() => handleDelete(pool)}
                  class="p-2 rounded hover:bg-red-500/10 text-red-500"
                  title="Delete"
                >
                  <span class="material-symbols-outlined text-[18px]">delete</span>
                </button>
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </Card>

    <Modal
      isOpen={showBatchImportModal}
      title="Batch Import Proxies"
      onClose={closeBatchImportModal}
    >
      <div class="flex flex-col gap-4">
        <div>
          <label for="batch-proxy-text" class="text-sm font-medium text-text-main mb-1 block">Paste Proxy List (One per line)</label>
          <textarea
            id="batch-proxy-text"
            value={batchImportText}
            oninput={(e) => (batchImportText = e.target.value)}
            placeholder={"http://user:pass@127.0.0.1:7897\n127.0.0.1:7897:user:pass"}
            class="w-full min-h-[180px] py-2.5 px-3.5 text-sm text-text-main lg-inset rounded-[14px] focus:outline-none focus:ring-2 focus:ring-primary/25 focus:border-primary/50 transition-all"
          ></textarea>
          <p class="text-xs text-text-muted mt-1">
            Supported formats: protocol://user:pass@host:port, host:port:user:pass
          </p>
        </div>

        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button fullWidth onClick={handleBatchImport} disabled={!batchImportText.trim() || importing}>
            {importing ? "Importing..." : "Import"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeBatchImportModal} disabled={importing}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <Modal
      isOpen={showVercelModal}
      title="Deploy Vercel Relay"
      onClose={closeVercelModal}
    >
      <div class="flex flex-col gap-4">
        <div class="rounded-lg bg-blue-500/5 border border-blue-500/10 p-3 flex flex-col gap-1.5">
          <p class="text-sm text-text-main font-medium">What is Vercel Relay?</p>
          <p class="text-xs text-text-muted">
            Deploys an edge relay function to Vercel. All AI provider requests will be forwarded through Vercel's edge network, masking your real IP from providers.
          </p>
          <ul class="text-xs text-text-muted list-disc pl-4 space-y-0.5">
            <li>Your IP is replaced by Vercel's dynamic edge IPs (hundreds of IPs across 20+ global regions)</li>
            <li>Vercel serves millions of apps — providers can't block Vercel IPs without affecting legitimate traffic</li>
            <li>Free tier: 100GB bandwidth/month, 500K edge invocations</li>
            <li>Deploy multiple relays on different accounts for more IP diversity</li>
          </ul>
        </div>
        <Input
          label="Vercel API Token"
          value={vercelForm.vercelToken}
          onChange={(e) => (vercelForm = { ...vercelForm, vercelToken: e.target.value })}
          placeholder="your-vercel-api-token"
          type="password"
        >
          {#snippet hint()}
            Token is used once for deployment and not stored. <a href="https://vercel.com/account/tokens" target="_blank" rel="noopener noreferrer" class="text-primary hover:underline">Get token →</a>
          {/snippet}
        </Input>
        <Input
          label="Project Name"
          value={vercelForm.projectName}
          onChange={(e) => (vercelForm = { ...vercelForm, projectName: e.target.value })}
          placeholder="my-relay"
          hint="Unique name for your Vercel project. Leave empty for auto-generated name."
        />
        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button
            fullWidth
            onClick={handleVercelDeploy}
            disabled={!vercelForm.vercelToken.trim() || deploying}
          >
            {deploying ? "Deploying... (may take ~1 min)" : "Deploy"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeVercelModal} disabled={deploying}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <Modal
      isOpen={showCloudflareModal}
      title="Deploy Cloudflare Relay"
      onClose={closeCloudflareModal}
    >
      <div class="flex flex-col gap-4">
        <div class="rounded-lg bg-orange-500/5 border border-orange-500/10 p-3 flex flex-col gap-1.5">
          <p class="text-sm text-text-main font-medium">What is Cloudflare Relay?</p>
          <p class="text-xs text-text-muted">
            Deploys a Cloudflare Worker as a proxy relay. All AI provider requests will be forwarded through Cloudflare's global edge network.
          </p>
          <ul class="text-xs text-text-muted list-disc pl-4 space-y-0.5">
            <li>High performance global routing and IP masking via Cloudflare Workers</li>
            <li>Free tier: 100,000 requests per day</li>
            <li>Requires Cloudflare Account ID and a Workers API Token (Edit Workers permission)</li>
          </ul>
          <div class="mt-2 pt-2 border-t border-orange-500/10 text-xs text-text-muted">
            <p class="font-medium text-text-main mb-1">How to generate your API Token:</p>
            <ol class="list-decimal pl-4 space-y-0.5">
              <li>Go to <b>My Profile</b> → <b>API Tokens</b> → <b>Create Token</b></li>
              <li>Scroll down to <b>Custom Token</b> and click <b>Get started</b></li>
              <li>Under <b>Permissions</b>: Account | Workers Scripts | Edit</li>
              <li>Under <b>Account Resources</b>: Include | Account | <i>Your Account Name</i></li>
              <li>Click <b>Continue to summary</b> → <b>Create Token</b></li>
            </ol>
          </div>
        </div>
        <Input
          label="Account ID"
          value={cloudflareForm.accountId}
          onChange={(e) => (cloudflareForm = { ...cloudflareForm, accountId: e.target.value })}
          placeholder="your-cloudflare-account-id"
          hint="Found on the right side of the Cloudflare dashboard overview page."
        />
        <Input
          label="API Token"
          value={cloudflareForm.apiToken}
          onChange={(e) => (cloudflareForm = { ...cloudflareForm, apiToken: e.target.value })}
          placeholder="your-cloudflare-api-token"
          type="password"
        >
          {#snippet hint()}
            Requires "Workers Scripts: Edit" permission. <a href="https://dash.cloudflare.com/profile/api-tokens" target="_blank" rel="noopener noreferrer" class="text-primary hover:underline">Get token →</a>
          {/snippet}
        </Input>
        <Input
          label="Worker Name"
          value={cloudflareForm.projectName}
          onChange={(e) => (cloudflareForm = { ...cloudflareForm, projectName: e.target.value })}
          placeholder="my-relay"
          hint="Unique name for your Cloudflare Worker. Leave empty for auto-generated name."
        />
        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button
            fullWidth
            onClick={handleCloudflareDeploy}
            disabled={!cloudflareForm.accountId.trim() || !cloudflareForm.apiToken.trim() || deploying}
          >
            {deploying ? "Deploying..." : "Deploy Worker"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeCloudflareModal} disabled={deploying}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <Modal
      isOpen={showDenoModal}
      title="Deploy Deno Relay"
      onClose={closeDenoModal}
    >
      <div class="flex flex-col gap-4">
        <div class="rounded-lg bg-black/5 dark:bg-white/5 border border-black/10 dark:border-white/10 p-3 flex flex-col gap-1.5">
          <p class="text-sm text-text-main font-medium">What is Deno Relay?</p>
          <p class="text-xs text-text-muted">
            Deploys a relay worker to Deno Deploy's global edge network. All AI provider requests are forwarded through Deno's edge, masking your real IP.
          </p>
          <ul class="text-xs text-text-muted list-disc pl-4 space-y-0.5">
            <li>Deno Deploy v2 runs on a high-performance global edge network</li>
            <li>Free tier: 1M requests & 100GiB outbound traffic per month</li>
            <li>No per-request CPU time limits (unlike Vercel/Cloudflare)</li>
            <li>Support up to 20 active apps & 50 custom domains</li>
            <li>Deploy multiple relays for maximum IP diversity</li>
          </ul>
          <div class="mt-2 pt-2 border-t border-black/10 dark:border-white/10 text-xs text-text-muted">
            <p class="font-medium text-text-main mb-1">How to generate API token:</p>
            <ol class="list-decimal pl-4 space-y-0.5">
              <li>Go to <b>console.deno.com</b></li>
              <li>Select your <b>Organization</b> → <b>Settings</b> → <b>Organization Tokens</b></li>
              <li>Create a <b>Organization Token</b> (prefix <b>ddo_</b>)</li>
            </ol>
          </div>
        </div>
        <Input
          label="Deno Deploy API Token"
          value={denoForm.denoToken}
          onChange={(e) => (denoForm = { ...denoForm, denoToken: e.target.value })}
          placeholder="ddo_xxxxxxxxxxxxxxxx"
          hint="Token is used once for deployment, not stored. Found in Organization Settings."
          type="password"
        />
        <Input
          label="Organization Domain"
          value={denoForm.orgDomain}
          onChange={(e) => (denoForm = { ...denoForm, orgDomain: e.target.value })}
          placeholder="your-org.deno.net"
          hint="Organization's default domain. Your relay URL will be in the format: https://my-relay.your-org.deno.net"
        />
        <Input
          label="App Name"
          value={denoForm.projectName}
          onChange={(e) => (denoForm = { ...denoForm, projectName: e.target.value })}
          placeholder="deno-relay"
          hint="Unique app name. Leave empty for auto-generated name."
        />
        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button
            fullWidth
            onClick={handleDenoDeploy}
            disabled={!denoForm.denoToken.trim() || !denoForm.orgDomain.trim() || deploying}
          >
            {deploying ? "Deploying..." : "Deploy Relay"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeDenoModal} disabled={deploying}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <Modal
      isOpen={showNetlifyModal}
      title="Deploy Netlify Relay"
      onClose={closeNetlifyModal}
    >
      <div class="flex flex-col gap-4">
        <div class="rounded-lg bg-teal-500/5 border border-teal-500/10 p-3 flex flex-col gap-1.5">
          <p class="text-sm text-text-main font-medium">What is Netlify Relay?</p>
          <p class="text-xs text-text-muted">
            Deploys a serverless relay function to Netlify's global edge network. All AI provider requests are forwarded through Netlify's edge, masking your real IP.
          </p>
          <ul class="text-xs text-text-muted list-disc pl-4 space-y-0.5">
            <li>Runs on Netlify Functions with a 60-second execution limit and streaming support</li>
            <li>Free tier: 125,000 function invocations and 100GB bandwidth per month</li>
            <li>Relay URL format: https://your-site.netlify.app/.netlify/functions/relay</li>
            <li>Deploy multiple relays on different accounts for more IP diversity</li>
          </ul>
          <div class="mt-2 pt-2 border-t border-teal-500/10 text-xs text-text-muted">
            <p class="font-medium text-text-main mb-1">How to generate API token:</p>
            <ol class="list-decimal pl-4 space-y-0.5">
              <li>Go to <b>User Settings</b> → <b>Applications</b> → <b>Personal access tokens</b></li>
              <li>Select <b>New access token</b> and generate a token</li>
              <li>Copy the token — you won't see it again after leaving the page</li>
            </ol>
          </div>
        </div>
        <Input
          label="Netlify API Token"
          value={netlifyForm.netlifyToken}
          onChange={(e) => (netlifyForm = { ...netlifyForm, netlifyToken: e.target.value })}
          placeholder="nfp_xxxxxxxxxxxxxxxx"
          type="password"
        >
          {#snippet hint()}
            Token is used once for deployment and not stored. <a href="https://app.netlify.com/user/applications#personal-access-tokens" target="_blank" rel="noopener noreferrer" class="text-primary hover:underline">Get token →</a>
          {/snippet}
        </Input>
        <Input
          label="Site Name"
          value={netlifyForm.projectName}
          onChange={(e) => (netlifyForm = { ...netlifyForm, projectName: e.target.value })}
          placeholder="netlify-relay"
          hint="Unique site name (lowercase letters, numbers, hyphens). Your relay URL will be https://site-name.netlify.app/.netlify/functions/relay"
        />
        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button
            fullWidth
            onClick={handleNetlifyDeploy}
            disabled={!netlifyForm.netlifyToken.trim() || deploying}
          >
            {deploying ? "Deploying... (may take ~1 min)" : "Deploy"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeNetlifyModal} disabled={deploying}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <Modal
      isOpen={showFormModal}
      title={editingProxyPool ? "Edit Proxy Pool" : "Add Proxy Pool"}
      onClose={closeFormModal}
    >
      <div class="flex flex-col gap-4">
        <Input
          label="Name"
          value={formData.name}
          onChange={(e) => (formData = { ...formData, name: e.target.value })}
          placeholder="Office Proxy"
        />
        <Input
          label="Proxy URL"
          value={formData.proxyUrl}
          onChange={(e) => (formData = { ...formData, proxyUrl: e.target.value })}
          placeholder="http://127.0.0.1:7897"
        />
        <Input
          label="No Proxy"
          value={formData.noProxy}
          onChange={(e) => (formData = { ...formData, noProxy: e.target.value })}
          placeholder="localhost,127.0.0.1,.internal"
          hint="Comma-separated hosts/domains to bypass proxy"
        />

        <div class="flex flex-col gap-3 rounded-lg border border-border/50 p-3 sm:flex-row sm:items-center sm:justify-between">
          <div>
            <p class="font-medium text-sm">Active</p>
            <p class="text-xs text-text-muted">Inactive pools are ignored by runtime resolution.</p>
          </div>
          <Toggle
            checked={formData.isActive === true}
            onChange={() => (formData = { ...formData, isActive: !formData.isActive })}
            disabled={saving}
          />
        </div>

        <div class="flex flex-col gap-3 rounded-lg border border-border/50 p-3 sm:flex-row sm:items-center sm:justify-between">
          <div>
            <p class="font-medium text-sm">Strict Proxy</p>
            <p class="text-xs text-text-muted">Fail request if proxy is unreachable instead of falling back to direct.</p>
          </div>
          <Toggle
            checked={formData.strictProxy === true}
            onChange={() => (formData = { ...formData, strictProxy: !formData.strictProxy })}
            disabled={saving}
          />
        </div>

        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <Button
            fullWidth
            onClick={handleSave}
            disabled={!formData.name.trim() || !formData.proxyUrl.trim() || saving}
          >
            {saving ? "Saving..." : "Save"}
          </Button>
          <Button fullWidth variant="ghost" onClick={closeFormModal} disabled={saving}>
            Cancel
          </Button>
        </div>
      </div>
    </Modal>

    <!-- Confirm Modal -->
    <ConfirmModal
      isOpen={!!confirmState}
      onClose={() => (confirmState = null)}
      onConfirm={confirmState?.onConfirm}
      title={confirmState?.title || "Confirm"}
      message={confirmState?.message}
      variant="danger"
    />
  </div>
{/if}
