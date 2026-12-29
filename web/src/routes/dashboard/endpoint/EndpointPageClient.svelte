<script>
  import { untrack } from "svelte";
  import { Card, Button, Input, Modal, CardSkeleton, Toggle, ConfirmModal, SegmentedControl } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import {
    TUNNEL_BENEFITS,
    TUNNEL_PING_INTERVAL_MS,
    TUNNEL_PING_MAX_MS,
    STATUS_POLL_FAST_MS,
    REACHABLE_MISS_THRESHOLD,
    CLIENT_PING_FAST_MS,
  } from "./endpointConstants";
  import { clientPingUrl, clientPingAny } from "./endpointPing";
  import useSettingsStore from "$lib/store/settingsStore";
  import EndpointRow from "./components/EndpointRow.svelte";
  import StatusAlert from "./components/StatusAlert.svelte";
  import Tooltip from "./components/Tooltip.svelte";
  import SecurityWarning from "./components/SecurityWarning.svelte";
  import { KEY_ACCESS_UNRESTRICTED } from "$lib/shared/constants/keyAccess.js";
  import KeyAccessControls from "./components/KeyAccessControls.svelte";
  import KeyAccessSummary from "./components/KeyAccessSummary.svelte";
  import { keyEditPatch } from "./components/keyAccessDraft";
  import styles from "./components/KeyEditor.module.css";
  import KeyLimitFields, {
    limitFormFromKey,
    limitFormError,
    limitPayloadFromForm,
  } from "./components/KeyLimitFields.svelte";
  import KeyLimitBadge from "./components/KeyLimitBadge.svelte";
  import KeyLimitMeter from "./components/KeyLimitMeter.svelte";
  import { API_KEY_NAME_MAX_LENGTH, API_KEY_NOTE_MAX_LENGTH } from "$lib/shared/constants/apiKeys.js";

  let { machineId = "" } = $props();

  let keys = $state([]);
  let loading = $state(true);
  let showAddModal = $state(false);
  let newKeyName = $state("");
  let newKeyLimits = $state(limitFormFromKey(null));
  let newKeyOrgId = $state("");
  let organizations = $state([]);
  let createError = $state("");
  let createdKey = $state(null);
  let savingKey = $state(false);
  let editAccess = $state(KEY_ACCESS_UNRESTRICTED);
  let pickerOpen = $state(false);
  let confirmState = $state(null);
  let editKey = $state(null);
  let editName = $state("");
  let editNote = $state("");
  let editOrgId = $state("");
  let editError = $state("");
  let editLimits = $state(limitFormFromKey(null));
  let usageKey = $state(null);
  let usageData = $state(null);
  let usageLoading = $state(false);
  let usagePeriod = $state("7d");
  const USAGE_PERIODS = [
    { value: "today", label: "Today" },
    { value: "24h", label: "24h" },
    { value: "7d", label: "7D" },
    { value: "30d", label: "30D" },
    { value: "60d", label: "60D" },
    { value: "all", label: "All" },
  ];

  let requireApiKey = $state(false);
  let requireLogin = $state(true);
  let hasPassword = $state(true);
  let tunnelDashboardAccess = $state(false);

  // Cloudflare Tunnel state
  let tunnelChecking = $state(true);
  let tunnelEnabled = $state(false);
  let tunnelReachable = $state(false);
  let tunnelUrl = $state("");
  let tunnelPublicUrl = $state("");
  let tunnelLoading = $state(false);
  let tunnelProgress = $state("");
  let tunnelStatus = $state(null);
  let showEnableTunnelModal = $state(false);
  let showDisableTunnelModal = $state(false);

  // Tailscale state
  let tsEnabled = $state(false);
  let tsReachable = $state(false);
  let tsUrl = $state("");
  let tsLoading = $state(false);
  let tsProgress = $state("");
  let tsStatus = $state(null);
  let tsAuthUrl = $state("");
  let tsAuthLabel = $state("");
  let tsInstalled = $state(null);
  let tsInstalling = $state(false);
  let tsInstallLog = $state([]);
  let tsSudoPassword = $state("");
  let tsConnecting = $state(false);
  let showTsModal = $state(false);
  let showDisableTsModal = $state(false);
  let tsLogEl = $state(null);

  // Non-reactive refs
  let tunnelMissCount = 0;
  let tsMissCount = 0;
  let tunnelClientReachable = false;
  let tsClientReachable = false;
  let tunnelEverReachableFlag = false;
  let tsEverReachableFlag = false;
  let tunnelEverReachable = $state(false);
  let tsEverReachable = $state(false);

  let visibleKeys = $state(new Set());
  let isRemoteHost = $state(false);
  let baseUrl = $state("/v1");

  const clip = useCopyToClipboard();

  let isLoginUnsafe = $derived(!requireLogin || !hasPassword);
  let unsafeReason = $derived(
    !requireLogin
      ? 'Enable "Require login" and set a custom password before activating the tunnel.'
      : "Change the default dashboard password before activating the tunnel."
  );

  $effect(() => {
    if (typeof window !== "undefined") {
      isRemoteHost = !["localhost", "127.0.0.1", "::1"].includes(window.location.hostname);
      baseUrl = `${window.location.origin}/v1`;
    }
  });

  $effect(() => {
    void tsInstallLog;
    if (tsLogEl) tsLogEl.scrollTop = tsLogEl.scrollHeight;
  });

  $effect(() => {
    untrack(() => {
      fetchData({ provisionDefault: true });
      loadSettings();
    });
  });

  // Status poll: only while degraded (not yet reachable)
  $effect(() => {
    const anyEnabled = tunnelEnabled || tsEnabled;
    if (!anyEnabled) return;
    const tunnelHealthy = !tunnelEnabled || tunnelReachable;
    const tsHealthy = !tsEnabled || tsReachable;
    const allHealthy = tunnelHealthy && tsHealthy;
    const onVisible = () => {
      if (!document.hidden) syncTunnelStatus();
    };
    document.addEventListener("visibilitychange", onVisible);
    if (allHealthy) {
      return () => document.removeEventListener("visibilitychange", onVisible);
    }
    const timer = setInterval(() => {
      if (!document.hidden) syncTunnelStatus();
    }, STATUS_POLL_FAST_MS);
    return () => {
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
    };
  });

  // Browser-side periodic ping
  $effect(() => {
    const tEn = tunnelEnabled;
    const tU = tunnelUrl;
    const tPub = tunnelPublicUrl;
    const sEn = tsEnabled;
    const sU = tsUrl;
    const tReach = tunnelReachable;
    const sReach = tsReachable;

    const probeBoth = async () => {
      if (document.hidden) return;
      if (tEn && (tU || tPub)) {
        const ok = await clientPingAny(tPub, tU);
        tunnelClientReachable = ok;
        if (ok) {
          tunnelMissCount = 0;
          tunnelReachable = true;
          if (!tunnelEverReachableFlag) {
            tunnelEverReachableFlag = true;
            tunnelEverReachable = true;
          }
        } else {
          tunnelMissCount += 1;
          if (tunnelMissCount >= REACHABLE_MISS_THRESHOLD) tunnelReachable = false;
        }
      } else {
        tunnelClientReachable = false;
      }
      if (sEn && sU) {
        const ok = await clientPingUrl(sU);
        tsClientReachable = ok;
        if (ok) {
          tsMissCount = 0;
          tsReachable = true;
          if (!tsEverReachableFlag) {
            tsEverReachableFlag = true;
            tsEverReachable = true;
          }
        } else {
          tsMissCount += 1;
          if (tsMissCount >= REACHABLE_MISS_THRESHOLD) tsReachable = false;
        }
      } else {
        tsClientReachable = false;
      }
    };

    const anyEnabled = (tEn && (tU || tPub)) || (sEn && sU);
    if (!anyEnabled) return;
    untrack(() => {
      probeBoth();
    });
    const tunnelHealthy = !tEn || tReach;
    const tsHealthy = !sEn || sReach;
    if (tunnelHealthy && tsHealthy) return;
    const id = setInterval(probeBoth, CLIENT_PING_FAST_MS);
    return () => clearInterval(id);
  });

  function updateTunnelReachable() {
    if (tunnelClientReachable) {
      tunnelMissCount = 0;
      tunnelReachable = true;
      if (!tunnelEverReachableFlag) {
        tunnelEverReachableFlag = true;
        tunnelEverReachable = true;
      }
    } else {
      tunnelMissCount += 1;
      if (tunnelMissCount >= REACHABLE_MISS_THRESHOLD) tunnelReachable = false;
    }
  }

  function updateTsReachable() {
    if (tsClientReachable) {
      tsMissCount = 0;
      tsReachable = true;
      if (!tsEverReachableFlag) {
        tsEverReachableFlag = true;
        tsEverReachable = true;
      }
    } else {
      tsMissCount += 1;
      if (tsMissCount >= REACHABLE_MISS_THRESHOLD) tsReachable = false;
    }
  }

  async function syncTunnelStatus() {
    try {
      const statusRes = await fetch("/api/tunnel/status", { cache: "no-store" });
      if (!statusRes.ok) return;
      const data = await statusRes.json();
      tunnelUrl = data.tunnel?.tunnelUrl || "";
      tunnelPublicUrl = data.tunnel?.publicUrl || "";
      tunnelEnabled = data.tunnel?.settingsEnabled ?? data.tunnel?.enabled ?? false;
      updateTunnelReachable();

      tsUrl = data.tailscale?.tunnelUrl || "";
      tsEnabled = data.tailscale?.settingsEnabled ?? data.tailscale?.enabled ?? false;
      updateTsReachable();
    } catch {
      /* ignore poll errors */
    }
  }

  async function loadSettings() {
    tunnelChecking = true;
    try {
      const [settingsData, statusRes] = await Promise.all([
        useSettingsStore.getState().fetchSettings(),
        fetch("/api/tunnel/status", { cache: "no-store" }),
      ]);
      if (settingsData) {
        requireApiKey = settingsData.requireApiKey || false;
        requireLogin = settingsData.requireLogin !== false;
        hasPassword = settingsData.hasPassword || false;
        tunnelDashboardAccess = settingsData.tunnelDashboardAccess || false;
      }
      if (statusRes.ok) {
        const data = await statusRes.json();
        tunnelUrl = data.tunnel?.tunnelUrl || "";
        tunnelPublicUrl = data.tunnel?.publicUrl || "";
        tunnelEnabled = data.tunnel?.settingsEnabled ?? data.tunnel?.enabled ?? false;
        updateTunnelReachable();

        tsUrl = data.tailscale?.tunnelUrl || "";
        tsEnabled = data.tailscale?.settingsEnabled ?? data.tailscale?.enabled ?? false;
        updateTsReachable();
      }
    } catch (error) {
      console.log("Error loading settings:", error);
    } finally {
      tunnelChecking = false;
    }
  }

  async function handleTunnelDashboardAccess(value) {
    try {
      const updated = await useSettingsStore.getState().patchSettings({ tunnelDashboardAccess: value });
      if (updated) tunnelDashboardAccess = value;
    } catch (error) {
      console.log("Error updating tunnelDashboardAccess:", error);
    }
  }

  async function handleRequireApiKey(value) {
    try {
      const updated = await useSettingsStore.getState().patchSettings({ requireApiKey: value });
      if (updated) requireApiKey = value;
    } catch (error) {
      console.log("Error updating requireApiKey:", error);
    }
  }

  async function fetchData({ provisionDefault = false } = {}) {
    try {
      const fetchKeys = async () => {
        const res = await fetch("/api/keys");
        if (!res.ok) throw new Error("Failed to load API keys");
        const data = await res.json();
        if (!Array.isArray(data.keys)) throw new Error("Invalid API key list");
        return data.keys;
      };

      const fetchOrganizations = async () => {
        const res = await fetch("/api/organizations");
        if (!res.ok) return [];
        const data = await res.json();
        return Array.isArray(data.organizations) ? data.organizations : [];
      };

      let [existing, orgs] = await Promise.all([fetchKeys(), fetchOrganizations()]);
      if (provisionDefault && existing.length === 0) {
        try {
          const createRes = await fetch("/api/keys", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ name: "Default Key" }),
          });
          if (createRes.ok) existing = await fetchKeys();
        } catch {
          /* fall through to empty render */
        }
      }
      keys = existing;
      organizations = orgs;
    } catch (error) {
      console.log("Error fetching data:", error);
    } finally {
      loading = false;
    }
  }

  // Cloudflare Tunnel handlers
  async function pingTunnelHealth(...urls) {
    tunnelLoading = true;
    tunnelProgress = "Waiting for tunnel ready...";
    const targets = urls.filter(Boolean).map((u) => `${u}/api/health`);
    const start = Date.now();
    while (Date.now() - start < TUNNEL_PING_MAX_MS) {
      await new Promise((r) => setTimeout(r, TUNNEL_PING_INTERVAL_MS));
      const ok = await Promise.any(
        targets.map(async (h) => {
          const p = await fetch(h, { mode: "cors", cache: "no-store" });
          if (p.ok) return true;
          throw new Error("not ready");
        })
      ).catch(() => false);
      if (ok) {
        tunnelEnabled = true;
        tunnelLoading = false;
        tunnelProgress = "";
        return true;
      }
      if ((Date.now() - start) % 10000 < TUNNEL_PING_INTERVAL_MS) {
        try {
          const statusRes = await fetch("/api/tunnel/status");
          if (statusRes.ok) {
            const status = await statusRes.json();
            if (!status.tunnel?.enabled) {
              tunnelStatus = { type: "error", message: "Tunnel process stopped unexpectedly." };
              tunnelLoading = false;
              tunnelProgress = "";
              return false;
            }
          }
        } catch {
          /* ignore */
        }
      }
    }
    tunnelStatus = { type: "error", message: "Tunnel created but not reachable. Please try again." };
    tunnelLoading = false;
    tunnelProgress = "";
    return false;
  }

  async function handleEnableTunnel() {
    showEnableTunnelModal = false;
    tunnelLoading = true;
    tunnelStatus = null;
    tunnelProgress = "Creating tunnel...";

    let polling = true;
    const pollProgress = async () => {
      while (polling) {
        try {
          const r = await fetch("/api/tunnel/status");
          if (r.ok) {
            const s = await r.json();
            if (s.download?.downloading) {
              tunnelProgress = `Downloading cloudflared... ${s.download.progress}%`;
            } else if (polling) {
              tunnelProgress = "Creating tunnel...";
            }
          }
        } catch {
          /* ignore */
        }
        await new Promise((r) => setTimeout(r, 1000));
      }
    };
    pollProgress();

    try {
      const res = await fetch("/api/tunnel/enable", { method: "POST" });
      polling = false;
      const data = await res.json();
      if (!res.ok) {
        tunnelStatus = { type: "error", message: data.error || "Failed to enable tunnel" };
        return;
      }

      const url = data.tunnelUrl;
      if (!url) {
        tunnelStatus = { type: "error", message: "No tunnel URL returned" };
        return;
      }

      tunnelUrl = url;
      tunnelPublicUrl = data.publicUrl || "";
      await pingTunnelHealth(data.publicUrl, url);
    } catch (error) {
      tunnelStatus = { type: "error", message: error.message };
    } finally {
      polling = false;
      tunnelLoading = false;
      tunnelProgress = "";
    }
  }

  async function handleDisableTunnel() {
    tunnelLoading = true;
    tunnelStatus = null;
    try {
      const res = await fetch("/api/tunnel/disable", { method: "POST" });
      const data = await res.json();
      if (res.ok) {
        tunnelEnabled = false;
        tunnelUrl = "";
        showDisableTunnelModal = false;
        tunnelStatus = { type: "success", message: "Tunnel disabled" };
      } else {
        tunnelStatus = { type: "error", message: data.error || "Failed to disable tunnel" };
      }
    } catch (error) {
      tunnelStatus = { type: "error", message: error.message };
    } finally {
      tunnelLoading = false;
    }
  }

  // Tailscale handlers
  async function checkTailscaleInstalled() {
    tsInstalled = null;
    try {
      const res = await fetch("/api/tunnel/tailscale-check");
      if (res.ok) {
        const data = await res.json();
        tsInstalled = data.installed;
        return data;
      }
    } catch {
      /* ignore */
    }
    tsInstalled = false;
    return { installed: false };
  }

  async function handleInstallTailscale() {
    tsInstalling = true;
    tsStatus = null;
    tsInstallLog = [];
    try {
      const res = await fetch("/api/tunnel/tailscale-install", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ sudoPassword: tsSudoPassword }),
      });
      tsSudoPassword = "";

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";

      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const parts = buffer.split("\n\n");
        buffer = parts.pop() || "";
        for (const part of parts) {
          const lines = part.split("\n");
          let event = "progress";
          let data = null;
          for (const line of lines) {
            if (line.startsWith("event: ")) event = line.slice(7).trim();
            if (line.startsWith("data: ")) {
              try {
                data = JSON.parse(line.slice(6));
              } catch {
                /* skip */
              }
            }
          }
          if (!data) continue;
          if (event === "progress") {
            tsInstallLog = [...tsInstallLog.slice(-50), data.message];
          } else if (event === "done") {
            tsInstalled = true;
            tsInstalling = false;
            showTsModal = false;
            handleConnectTailscale();
            return;
          } else if (event === "error") {
            tsStatus = { type: "error", message: data.error || "Install failed" };
          }
        }
      }
    } catch (e) {
      tsStatus = { type: "error", message: e.message };
    } finally {
      tsInstalling = false;
    }
  }

  async function pingTsHealth(url) {
    tsProgress = "Waiting for Tailscale ready...";
    const healthUrl = `${url}/api/health`;
    const start = Date.now();
    while (Date.now() - start < TUNNEL_PING_MAX_MS) {
      await new Promise((r) => setTimeout(r, TUNNEL_PING_INTERVAL_MS));
      try {
        const ping = await fetch(healthUrl, { mode: "no-cors", cache: "no-store" });
        if (ping.ok || ping.type === "opaque") return true;
      } catch {
        /* not ready yet */
      }
    }
    return false;
  }

  function requestUserAuth(url, label) {
    tsAuthUrl = url;
    tsAuthLabel = label;
  }

  function clearUserAuth() {
    tsAuthUrl = "";
    tsAuthLabel = "";
  }

  async function handleConnectTailscale() {
    showTsModal = false;
    tsConnecting = true;
    tsLoading = true;
    tsStatus = null;
    tsProgress = "Connecting...";
    clearUserAuth();
    try {
      const res = await fetch("/api/tunnel/tailscale-enable", { method: "POST" });
      const data = await res.json();

      if (res.ok && data.success) {
        tsUrl = data.tunnelUrl || "";
        const reachable = await pingTsHealth(data.tunnelUrl);
        tsEnabled = true;
        tsStatus = reachable ? null : { type: "warning", message: "Connected but not reachable yet." };
        return;
      }

      if (data.needsLogin && data.authUrl) {
        requestUserAuth(data.authUrl, "Open Login Page");
        tsProgress = 'Login required — click "Open Login Page" to continue';
        for (let i = 0; i < 40; i++) {
          await new Promise((r) => setTimeout(r, 3000));
          try {
            const r2 = await fetch("/api/tunnel/tailscale-check");
            if (r2.ok) {
              const check = await r2.json();
              if (check.loggedIn) {
                clearUserAuth();
                tsProgress = "Starting funnel...";
                const res2 = await fetch("/api/tunnel/tailscale-enable", { method: "POST" });
                const data2 = await res2.json();
                if (res2.ok && data2.success) {
                  tsUrl = data2.tunnelUrl || "";
                  const ok2 = await pingTsHealth(data2.tunnelUrl);
                  tsEnabled = true;
                  tsStatus = ok2 ? null : { type: "warning", message: "Connected but not reachable yet." };
                } else if (data2.funnelNotEnabled && data2.enableUrl) {
                  await pollFunnelEnable(data2.enableUrl);
                } else {
                  tsStatus = { type: "error", message: data2.error || "Failed to start funnel" };
                }
                return;
              }
            }
          } catch {
            /* retry */
          }
        }
        clearUserAuth();
        tsStatus = { type: "error", message: "Login timed out. Please try again." };
        return;
      }

      if (data.funnelNotEnabled && data.enableUrl) {
        await pollFunnelEnable(data.enableUrl);
        return;
      }

      tsStatus = { type: "error", message: data.error || "Failed to connect" };
    } catch (error) {
      tsStatus = { type: "error", message: error.message };
    } finally {
      tsLoading = false;
      tsConnecting = false;
      tsProgress = "";
      clearUserAuth();
    }
  }

  async function pollFunnelEnable(enableUrl) {
    requestUserAuth(enableUrl, "Open Funnel Settings");
    tsProgress = 'Click "Open Funnel Settings" to enable Funnel...';
    for (let i = 0; i < 40; i++) {
      await new Promise((r) => setTimeout(r, 3000));
      try {
        const res = await fetch("/api/tunnel/tailscale-enable", { method: "POST" });
        const data = await res.json();
        if (res.ok && data.success) {
          clearUserAuth();
          tsUrl = data.tunnelUrl || "";
          const ok3 = await pingTsHealth(data.tunnelUrl);
          tsEnabled = true;
          tsStatus = ok3 ? null : { type: "warning", message: "Connected but not reachable yet." };
          return;
        }
        if (data.funnelNotEnabled) continue;
        if (data.error) {
          clearUserAuth();
          tsStatus = { type: "error", message: data.error };
          return;
        }
      } catch {
        /* retry */
      }
    }
    clearUserAuth();
    tsStatus = { type: "error", message: "Timed out waiting for Funnel to be enabled." };
  }

  async function handleDisableTailscale() {
    tsLoading = true;
    tsStatus = null;
    try {
      const res = await fetch("/api/tunnel/tailscale-disable", { method: "POST" });
      const data = await res.json();
      if (res.ok) {
        tsEnabled = false;
        tsUrl = "";
        showDisableTsModal = false;
        tsStatus = { type: "success", message: "Tailscale disabled" };
      } else {
        tsStatus = { type: "error", message: data.error || "Failed to disable Tailscale" };
      }
    } catch (e) {
      tsStatus = { type: "error", message: e.message };
    } finally {
      tsLoading = false;
    }
  }

  async function handleOpenTsModal() {
    tsStatus = null;
    tsInstallLog = [];
    const data = await checkTailscaleInstalled();
    if (data?.installed && data?.hasCachedPassword) {
      handleConnectTailscale();
    } else {
      showTsModal = true;
    }
  }

  function closeAddModal() {
    showAddModal = false;
    newKeyName = "";
    newKeyOrgId = "";
    newKeyLimits = limitFormFromKey(null);
    createError = "";
  }

  async function handleCreateKey() {
    if (savingKey || !newKeyName.trim()) return;
    const invalid = limitFormError(newKeyLimits);
    if (invalid) {
      createError = invalid;
      return;
    }

    savingKey = true;
    try {
      const res = await fetch("/api/keys", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: newKeyName.trim(),
          ...limitPayloadFromForm(newKeyLimits),
          ...(newKeyOrgId ? { organizationId: newKeyOrgId } : {}),
        }),
      });
      const data = await res.json().catch(() => ({}));

      if (res.ok) {
        await fetchData();
        closeAddModal();
        createdKey = data.key;
      } else {
        createError = data.error || "Failed to create key";
      }
    } catch (error) {
      console.log("Error creating key:", error);
      createError = "Failed to create key";
    } finally {
      savingKey = false;
    }
  }

  function handleDeleteKey(id) {
    confirmState = {
      title: "Delete API Key",
      message: "Delete this API key?",
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(`/api/keys/${id}`, { method: "DELETE" });
          if (res.ok) {
            keys = keys.filter((k) => k.id !== id);
            const next = new Set(visibleKeys);
            next.delete(id);
            visibleKeys = next;
          }
        } catch (error) {
          console.log("Error deleting key:", error);
        }
      },
    };
  }

  async function handleToggleKey(id, isActive) {
    try {
      const res = await fetch(`/api/keys/${id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ isActive }),
      });
      if (res.ok) {
        keys = keys.map((k) => (k.id === id ? { ...k, isActive } : k));
      }
    } catch (error) {
      console.log("Error toggling key:", error);
    }
  }

  function handleEditKey(key) {
    editKey = key;
    editName = key.name || "";
    editNote = key.note || "";
    editOrgId = key.organizationId || "";
    editLimits = limitFormFromKey(key);
    editAccess = key.access || KEY_ACCESS_UNRESTRICTED;
    editError = "";
  }

  async function openKeyUsage(key) {
    usageKey = key;
    usageData = null;
    usagePeriod = "7d";
    await loadKeyUsage();
  }

  async function loadKeyUsage() {
    if (!usageKey) return;
    usageLoading = true;
    try {
      const res = await fetch(
        `/api/usage/keys?period=${usagePeriod}&keyId=${encodeURIComponent(usageKey.id)}`
      );
      const data = await res.json().catch(() => ({}));
      usageData = res.ok ? data.keys?.[0] || null : null;
    } catch {
      usageData = null;
    } finally {
      usageLoading = false;
    }
  }

  async function handleSaveKeyEdit() {
    if (savingKey || !editKey || !editName.trim()) return;
    const invalid = limitFormError(editLimits);
    if (invalid) {
      editError = invalid;
      return;
    }
    const patch = keyEditPatch(editKey, {
      name: editName,
      note: editNote,
      access: editAccess,
      ...limitPayloadFromForm(editLimits),
    });
    if (editOrgId !== (editKey.organizationId || "")) {
      patch.organizationId = editOrgId || null;
    }
    if (!Object.keys(patch).length) {
      editKey = null;
      return;
    }

    savingKey = true;
    try {
      const res = await fetch(`/api/keys/${editKey.id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      const data = await res.json().catch(() => ({}));
      if (res.ok && data.key) {
        const limitsChanged = "limit" in patch || "expiresAt" in patch;
        const targetId = editKey.id;
        keys = keys.map((k) =>
          k.id === targetId
            ? { ...k, ...data.key, limitStatus: limitsChanged ? null : k.limitStatus }
            : k
        );
        await fetchData();
        editKey = null;
        editError = "";
      } else {
        editError = data.error || "Failed to save key";
      }
    } catch (error) {
      console.log("Error updating key:", error);
      editError = "Failed to save key";
    } finally {
      savingKey = false;
    }
  }

  function organizationName(id) {
    if (!id) return "";
    return organizations.find((o) => o.id === id)?.name || id;
  }

  function maskKey(fullKey) {
    if (!fullKey || fullKey.length <= 10) return fullKey || "";
    return fullKey.slice(0, 6) + "•".repeat(fullKey.length - 10) + fullKey.slice(-4);
  }

  function toggleKeyVisibility(keyId) {
    const next = new Set(visibleKeys);
    if (next.has(keyId)) next.delete(keyId);
    else next.add(keyId);
    visibleKeys = next;
  }

  let currentEndpoint = $derived(baseUrl);
</script>

{#snippet addKeyFooter()}
  <Button onClick={closeAddModal} variant="ghost" disabled={savingKey}>Cancel</Button>
  <Button onClick={handleCreateKey} loading={savingKey} disabled={!newKeyName.trim()}>Create</Button>
{/snippet}

{#snippet editKeyFooter()}
  <div class="flex w-full flex-col gap-2">
    {#if editError}
      <p role="alert" class="text-sm text-danger">{editError}</p>
    {/if}
    <div class="flex justify-end gap-2">
      <Button onClick={() => (editKey = null)} variant="ghost" disabled={savingKey}>Cancel</Button>
      <Button onClick={handleSaveKeyEdit} loading={savingKey} disabled={!editName.trim()}>Save</Button>
    </div>
  </div>
{/snippet}

{#if loading}
  <div class="flex flex-col gap-8">
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else}
  <div class="flex flex-col gap-8">
    <!-- Endpoint Card -->
    <Card class="lg-pane">
      <h2 class="text-lg font-semibold mb-4 flex items-center gap-2">
        <span class="material-symbols-outlined text-primary">api</span>
        API Endpoint
      </h2>

      <!-- Endpoint rows -->
      <div class="flex flex-col gap-2.5">
        <!-- Local -->
        <EndpointRow
          label="Local"
          url={currentEndpoint}
          copyId="local_url"
          copied={clip.copied}
          onCopy={clip.copy}
        />

        <!-- Cloudflare Tunnel -->
        <div class="flex items-center gap-2">
          <span class={`flex h-9 shrink-0 items-center text-xs font-mono min-w-[88px] ${tunnelEnabled ? "text-primary" : "text-text-muted"}`}>Tunnel</span>
          {#if tunnelEnabled && !tunnelLoading && tunnelReachable}
            <Input value={`${tunnelPublicUrl || tunnelUrl}/v1`} readonly aria-label="Tunnel endpoint URL" class="flex-1 font-mono text-sm" inputClassName="h-9 py-0" />
            <button
              type="button"
              aria-label="Copy tunnel URL"
              onclick={() => clip.copy(`${tunnelPublicUrl || tunnelUrl}/v1`, "tunnel_url")}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
            >
              <span class="material-symbols-outlined text-[18px]">{clip.copied === "tunnel_url" ? "check" : "content_copy"}</span>
            </button>
            <button
              type="button"
              onclick={() => (showDisableTunnelModal = true)}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Disable Tunnel"
              aria-label="Disable tunnel"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tunnelEnabled && !tunnelLoading && !tunnelReachable}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-amber-300 bg-amber-500/5 px-3 text-sm text-amber-600 dark:border-amber-800 dark:text-amber-400">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              {tunnelEverReachable ? "Tunnel reconnecting..." : "Tunnel checking..."}
            </div>
            <button
              type="button"
              onclick={() => (showDisableTunnelModal = true)}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Disable Tunnel"
              aria-label="Disable tunnel"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tunnelLoading}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-border bg-surface-2 px-3 text-sm text-text-muted">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              {tunnelProgress || "Creating tunnel..."}
            </div>
            <button
              type="button"
              onclick={() => {
                tunnelLoading = false;
                tunnelProgress = "";
              }}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Stop"
              aria-label="Stop"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tunnelStatus?.type === "error"}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-red-300 bg-red-500/5 px-3 text-sm text-red-600 dark:border-red-800 dark:text-red-400">
              <span class="material-symbols-outlined text-sm">error</span>
              {tunnelStatus.message}
            </div>
            <Button size="md" variant="primary" icon="cloud_upload" className="lg-btn-compact" onClick={() => (showEnableTunnelModal = true)}>Enable</Button>
          {:else if tunnelChecking}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-border bg-surface-2 px-3 text-sm text-text-muted">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              Checking...
            </div>
            <button
              type="button"
              onclick={() => (tunnelChecking = false)}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Stop"
              aria-label="Stop"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else}
            <Button
              size="md"
              variant="primary"
              icon="cloud_upload"
              className="lg-btn-compact"
              onClick={() => {
                if (isLoginUnsafe) {
                  tunnelStatus = { type: "error", message: `Security required: ${unsafeReason}` };
                  return;
                }
                if (!requireApiKey) {
                  tunnelStatus = { type: "error", message: 'Security required: Enable "Require API key" before activating the tunnel.' };
                  return;
                }
                showEnableTunnelModal = true;
              }}
            >
              Enable
            </Button>
          {/if}
        </div>

        <!-- Tailscale -->
        <div class="flex items-center gap-2">
          <span class={`flex h-9 shrink-0 items-center text-xs font-mono min-w-[88px] ${tsEnabled ? "text-primary" : "text-text-muted"}`}>Tailscale</span>
          {#if tsEnabled && !tsLoading && tsReachable}
            <Input value={`${tsUrl}/v1`} readonly aria-label="Tailscale endpoint URL" class="flex-1 font-mono text-sm" inputClassName="h-9 py-0" />
            <button
              type="button"
              aria-label="Copy Tailscale URL"
              onclick={() => clip.copy(`${tsUrl}/v1`, "ts_url")}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
            >
              <span class="material-symbols-outlined text-[18px]">{clip.copied === "ts_url" ? "check" : "content_copy"}</span>
            </button>
            <button
              type="button"
              onclick={() => (showDisableTsModal = true)}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Disable Tailscale"
              aria-label="Disable Tailscale"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tsEnabled && !tsLoading && !tsReachable}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-amber-300 bg-amber-500/5 px-3 text-sm text-amber-600 dark:border-amber-800 dark:text-amber-400">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              {tsEverReachable ? "Tailscale reconnecting..." : "Tailscale checking..."}
            </div>
            <button
              type="button"
              onclick={() => (showDisableTsModal = true)}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Disable Tailscale"
              aria-label="Disable Tailscale"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tsLoading || tsConnecting}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-border bg-surface-2 px-3 text-sm text-text-muted">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              {tsProgress || "Connecting..."}
            </div>
            {#if tsAuthUrl}
              <Button
                size="sm"
                variant="secondary"
                icon="open_in_new"
                onClick={() => window.open(tsAuthUrl, "tailscale_auth", "width=600,height=700,noopener,noreferrer")}
              >
                {tsAuthLabel || "Open"}
              </Button>
            {/if}
            <button
              type="button"
              onclick={() => {
                tsLoading = false;
                tsConnecting = false;
                tsProgress = "";
                clearUserAuth();
              }}
              class="flex size-9 shrink-0 items-center justify-center rounded-lg text-red-500 transition-colors hover:bg-red-500/10"
              title="Stop"
              aria-label="Stop"
            >
              <span class="material-symbols-outlined text-[18px]">power_settings_new</span>
            </button>
          {:else if tsStatus?.type === "error"}
            <div class="flex h-9 flex-1 items-center gap-2 rounded-lg border border-red-300 bg-red-500/5 px-3 text-sm text-red-600 dark:border-red-800 dark:text-red-400">
              <span class="material-symbols-outlined text-sm">error</span>
              {tsStatus.message}
            </div>
            <Button size="md" variant="primary" icon="vpn_lock" className="lg-btn-compact" onClick={handleOpenTsModal}>Enable</Button>
          {:else}
            <Button
              size="md"
              variant="primary"
              icon="vpn_lock"
              onClick={() => {
                if (isLoginUnsafe) {
                  tsStatus = { type: "error", message: `Security required: ${unsafeReason}` };
                  return;
                }
                handleOpenTsModal();
              }}
              className="lg-btn-compact bg-linear-to-r from-indigo-500 to-purple-500 hover:from-indigo-600 hover:to-purple-600 text-white!"
            >
              Enable
            </Button>
          {/if}
        </div>
      </div>

      <!-- Pre-enable security gate banner -->
      {#if isLoginUnsafe && !tunnelEnabled && !tsEnabled}
        <div class="mt-4">
          <SecurityWarning
            message={unsafeReason}
            action={{ label: "Open settings", href: "/dashboard/profile" }}
          />
        </div>
      {/if}

      <!-- Security warnings when tunnel or tailscale is active -->
      {#if tunnelEnabled || tsEnabled}
        <div class="mt-4 flex flex-col gap-2">
          {#if !requireApiKey}
            <SecurityWarning
              message="Require API key is disabled — your endpoint is publicly accessible without authentication."
              action={{ label: "Enable", href: "#require-api-key" }}
            />
          {/if}
          {#if !requireLogin || !hasPassword}
            <SecurityWarning
              message={!requireLogin
                ? "Require login is disabled — anyone can access your dashboard via tunnel."
                : "Dashboard uses the default password — change it in Profile settings."}
              action={{
                label: !requireLogin ? "Enable" : "Change password",
                href: "/dashboard/profile",
              }}
            />
          {/if}
        </div>
      {/if}

      <!-- Tunnel dashboard access option -->
      {#if tunnelEnabled || tsEnabled}
        <div class="mt-4 pt-4 border-t border-border flex items-center gap-3">
          <Toggle
            checked={tunnelDashboardAccess}
            onChange={() => handleTunnelDashboardAccess(!tunnelDashboardAccess)}
          />
          <div class="flex items-center gap-1.5">
            <p class="font-medium text-sm">Allow dashboard access via tunnel</p>
            <Tooltip text="When enabled, the dashboard can be accessed through your tunnel or Tailscale URL (login still required). When disabled, dashboard access via tunnel/Tailscale is completely blocked." />
          </div>
        </div>
      {/if}
    </Card>

    <!-- API Keys -->
    <Card id="require-api-key" class="lg-pane">
      <div class="flex items-center justify-between mb-4">
        <h2 class="text-lg font-semibold flex items-center gap-2">
          <span class="material-symbols-outlined text-primary">vpn_key</span>
          API Keys
        </h2>
        {#if keys.length > 0}
          <Button icon="add" onClick={() => (showAddModal = true)}>
            Create Key
          </Button>
        {/if}
      </div>

      <div class="flex items-center justify-between pb-4 mb-4 border-b border-border">
        <div>
          <p class="font-medium">Require API key</p>
          <p class="text-sm text-text-muted">
            Requests without a valid key will be rejected
          </p>
        </div>
        <Toggle
          checked={requireApiKey}
          onChange={() => handleRequireApiKey(!requireApiKey)}
        />
      </div>

      {#if isRemoteHost && !requireApiKey}
        <div class="mb-4 -mt-2">
          <SecurityWarning message="Endpoint is exposed without an API key." />
        </div>
      {/if}

      {#if keys.length === 0}
        <div class="text-center py-12">
          <div class="inline-flex items-center justify-center w-16 h-16 rounded-full bg-primary/10 text-primary mb-4">
            <span class="material-symbols-outlined text-[32px]">vpn_key</span>
          </div>
          <p class="text-text-main font-medium mb-1">No API keys yet</p>
          <p class="text-sm text-text-muted mb-4">Create your first API key to get started</p>
          <Button icon="add" onClick={() => (showAddModal = true)}>
            Create Key
          </Button>
        </div>
      {:else}
        <div class="flex flex-col">
          {#each keys as key (key.id)}
            <div
              class={`group grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-2 py-3.5 border-b border-black/[0.03] dark:border-white/[0.03] last:border-b-0 ${key.isActive === false ? "opacity-60" : ""}`}
            >
              <div class="min-w-0">
                <div class="flex min-w-0 items-center gap-2">
                  <p class="truncate text-sm font-medium">{key.name}</p>
                  {#if key.isActive === false}
                    <span class="rounded-full bg-orange-500/10 px-2 py-0.5 text-[10px] font-medium text-orange-600 dark:text-orange-400">Paused</span>
                  {/if}
                  {#if key.organizationId}
                    <span class="rounded-full bg-primary/10 px-2 py-0.5 text-[10px] font-medium text-primary">{organizationName(key.organizationId)}</span>
                  {/if}
                  <KeyLimitBadge status={key.limitStatus} />
                </div>
                <div class="mt-1 flex min-w-0 flex-wrap items-center gap-1.5">
                  <code class="min-w-0 break-all font-mono text-xs text-text-muted">
                    {visibleKeys.has(key.id) ? key.key : maskKey(key.key)}
                  </code>
                  <div class="flex shrink-0 items-center">
                    <button
                      type="button"
                      aria-label={visibleKeys.has(key.id) ? "Hide key" : "Show key"}
                      onclick={() => toggleKeyVisibility(key.id)}
                      class="flex size-7 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
                      title={visibleKeys.has(key.id) ? "Hide key" : "Show key"}
                    >
                      <span class="material-symbols-outlined text-[16px]">
                        {visibleKeys.has(key.id) ? "visibility_off" : "visibility"}
                      </span>
                    </button>
                    <button
                      type="button"
                      aria-label="Copy API key"
                      onclick={() => clip.copy(key.key, key.id)}
                      class="flex size-7 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
                    >
                      <span class="material-symbols-outlined text-[16px]">
                        {clip.copied === key.id ? "check" : "content_copy"}
                      </span>
                    </button>
                  </div>
                </div>
                {#if key.note}
                  <p class="mt-1.5 truncate text-xs text-text-muted" title={key.note}>{key.note}</p>
                {/if}
              </div>
              <div class="flex items-center gap-1.5">
                <button
                  type="button"
                  aria-label={`View usage for API key ${key.name}`}
                  onclick={() => openKeyUsage(key)}
                  title="View usage"
                  class="flex size-8 items-center justify-center rounded-full text-text-muted opacity-100 transition-all hover:bg-black/5 hover:text-primary sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 dark:hover:bg-white/5"
                >
                  <span class="material-symbols-outlined text-[18px]">bar_chart</span>
                </button>
                <button
                  type="button"
                  aria-label={`Edit API key ${key.name}`}
                  onclick={() => handleEditKey(key)}
                  title="Edit key"
                  class="flex size-8 items-center justify-center rounded-full text-text-muted opacity-100 transition-all hover:bg-black/5 hover:text-primary sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 dark:hover:bg-white/5"
                >
                  <span class="material-symbols-outlined text-[18px]">edit</span>
                </button>
                <Toggle
                  size="sm"
                  checked={key.isActive ?? true}
                  onChange={(checked) => {
                    if (key.isActive && !checked) {
                      confirmState = {
                        title: "Pause API Key",
                        message: `Pause API key "${key.name}"?\n\nThis key will stop working immediately but can be resumed later.`,
                        onConfirm: async () => {
                          confirmState = null;
                          handleToggleKey(key.id, checked);
                        },
                      };
                    } else {
                      handleToggleKey(key.id, checked);
                    }
                  }}
                  title={key.isActive ? "Pause key" : "Resume key"}
                />
                <button
                  type="button"
                  aria-label={`Delete API key ${key.name}`}
                  onclick={() => handleDeleteKey(key.id)}
                  class="flex size-8 items-center justify-center rounded-full text-red-500 opacity-100 transition-all hover:bg-red-500/10 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100"
                >
                  <span class="material-symbols-outlined text-[18px]">delete</span>
                </button>
              </div>
              <div class="col-span-2 flex flex-wrap items-center gap-x-4 gap-y-1.5">
                <span class="text-xs text-text-muted">
                  Created {new Date(key.createdAt).toLocaleDateString()}
                </span>
                <KeyAccessSummary access={key.access} onEdit={() => handleEditKey(key)} />
                <KeyLimitMeter status={key.limitStatus} />
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </Card>

    <!-- Add Key Modal -->
    <Modal
      isOpen={showAddModal}
      title="Create API Key"
      size="xl"
      className={styles.editor}
      onClose={() => !savingKey && closeAddModal()}
      footer={addKeyFooter}
    >
      <fieldset disabled={savingKey} class={styles.content}>
        <Input
          label="Key Name"
          maxlength={API_KEY_NAME_MAX_LENGTH}
          value={newKeyName}
          onChange={(e) => (newKeyName = e.target.value)}
          placeholder="Production Key"
        />
        <KeyLimitFields
          idPrefix="new-key"
          value={newKeyLimits}
          onChange={(v) => {
            newKeyLimits = v;
            createError = "";
          }}
        />
        <div class="flex flex-col gap-1.5">
          <label for="new-key-org" class="text-sm font-medium text-text-main">Organization</label>
          <select
            id="new-key-org"
            value={newKeyOrgId}
            onchange={(e) => (newKeyOrgId = e.currentTarget.value)}
            disabled={organizations.length === 0}
            class="w-full py-2.5 px-3.5 text-sm text-text-main lg-inset rounded-[14px] focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 disabled:opacity-60"
          >
            <option value="">{organizations.length === 0 ? "No organizations yet" : "No organization"}</option>
            {#each organizations as org (org.id)}
              <option value={org.id}>{org.name}</option>
            {/each}
          </select>
          {#if organizations.length === 0}
            <p class="text-xs text-text-muted">
              Create one in <a href="/dashboard/organizations" class="text-primary hover:underline">Organizations</a> to group API keys.
            </p>
          {/if}
        </div>
        <p class="text-xs text-text-muted">
          New keys allow all models. To limit access, edit the key before sharing it.
        </p>
        {#if createError}
          <p role="alert" class="text-sm text-danger">{createError}</p>
        {/if}
      </fieldset>
    </Modal>

    <!-- Edit Key Modal -->
    <Modal
      isOpen={!!editKey}
      title="Edit API Key"
      size="xl"
      className={styles.editor}
      inert={pickerOpen}
      onClose={() => !savingKey && (editKey = null)}
      footer={editKeyFooter}
    >
      <fieldset disabled={savingKey} class={styles.content}>
        <Input
          label="Key Name"
          value={editName}
          onChange={(e) => (editName = e.target.value)}
          placeholder="Production Key"
          maxlength={API_KEY_NAME_MAX_LENGTH}
          required
        />
        <KeyLimitFields
          idPrefix="edit-key"
          value={editLimits}
          onChange={(v) => {
            editLimits = v;
            editError = "";
          }}
        />
        <KeyAccessControls
          access={editAccess}
          onChange={(access) => {
            editAccess = access;
            editError = "";
          }}
          {pickerOpen}
          setPickerOpen={(v) => (pickerOpen = v)}
        />
        <div class="flex flex-col gap-1.5">
          <label for="edit-key-org" class="text-sm font-medium text-text-main">Organization</label>
          <select
            id="edit-key-org"
            value={editOrgId}
            onchange={(e) => {
              editOrgId = e.currentTarget.value;
              editError = "";
            }}
            disabled={organizations.length === 0}
            class="w-full py-2.5 px-3.5 text-sm text-text-main lg-inset rounded-[14px] focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 disabled:opacity-60"
          >
            <option value="">{organizations.length === 0 ? "No organizations yet" : "No organization"}</option>
            {#each organizations as org (org.id)}
              <option value={org.id}>{org.name}</option>
            {/each}
          </select>
          {#if organizations.length === 0}
            <p class="text-xs text-text-muted">
              Create one in <a href="/dashboard/organizations" class="text-primary hover:underline">Organizations</a> to group API keys.
            </p>
          {/if}
        </div>
        <div class="flex flex-col gap-1.5">
          <div class="flex items-center justify-between">
            <label for="key-note" class="text-sm font-medium text-text-main">Note</label>
            <span class="text-xs text-text-muted">{editNote.length}/{API_KEY_NOTE_MAX_LENGTH}</span>
          </div>
          <textarea
            id="key-note"
            rows={2}
            value={editNote}
            oninput={(e) => (editNote = e.currentTarget.value)}
            placeholder="What is this key used for?"
            maxlength={API_KEY_NOTE_MAX_LENGTH}
            class="w-full resize-y rounded-[14px] lg-inset px-3.5 py-2.5 text-base text-text-main placeholder-text-muted/70 sm:text-sm"
          ></textarea>
        </div>
      </fieldset>
    </Modal>

    <!-- Key Usage Modal -->
    <Modal
      isOpen={!!usageKey}
      title={`Key Usage${usageKey?.name ? ` — ${usageKey.name}` : ""}`}
      size="md"
      onClose={() => (usageKey = null)}
    >
      <div class="flex flex-col gap-4">
        <SegmentedControl
          options={USAGE_PERIODS}
          value={usagePeriod}
          ariaLabel="Usage period"
          onChange={(v) => {
            usagePeriod = v;
            loadKeyUsage();
          }}
        />
        {#if usageLoading}
          <p class="text-sm text-text-muted">Loading...</p>
        {:else if usageData}
          <div class="grid grid-cols-2 gap-3">
            <div class="rounded-lg bg-surface-2 p-3">
              <p class="text-xs text-text-muted">Requests</p>
              <p class="text-lg font-semibold">{usageData.requests ?? 0}</p>
            </div>
            <div class="rounded-lg bg-surface-2 p-3">
              <p class="text-xs text-text-muted">Cost</p>
              <p class="text-lg font-semibold">${Number(usageData.cost ?? 0).toFixed(4)}</p>
            </div>
            <div class="rounded-lg bg-surface-2 p-3">
              <p class="text-xs text-text-muted">Prompt Tokens</p>
              <p class="text-lg font-semibold">{usageData.promptTokens ?? 0}</p>
            </div>
            <div class="rounded-lg bg-surface-2 p-3">
              <p class="text-xs text-text-muted">Completion Tokens</p>
              <p class="text-lg font-semibold">{usageData.completionTokens ?? 0}</p>
            </div>
            <div class="col-span-2 rounded-lg bg-surface-2 p-3">
              <p class="text-xs text-text-muted">Last Used</p>
              <p class="text-sm font-medium">
                {usageData.lastUsed ? new Date(usageData.lastUsed).toLocaleString() : "Never"}
              </p>
            </div>
          </div>
        {:else}
          <p class="text-sm text-text-muted">No usage data for this period.</p>
        {/if}
      </div>
    </Modal>

    <!-- Created Key Modal -->
    <Modal
      isOpen={!!createdKey}
      title="API Key Created"
      onClose={() => (createdKey = null)}
    >
      <div class="flex flex-col gap-4">
        <div class="bg-yellow-50 dark:bg-yellow-900/20 border border-yellow-200 dark:border-yellow-800 rounded-lg p-4">
          <p class="text-sm text-yellow-800 dark:text-yellow-200 mb-2 font-medium">
            Save this key now!
          </p>
          <p class="text-sm text-yellow-600 dark:text-yellow-300">
            Store this key securely. You can view or copy it later from the API Keys list.
          </p>
        </div>
        <div class="flex gap-2">
          <Input
            value={createdKey || ""}
            readonly
            class="flex-1 font-mono text-sm"
          />
          <Button
            variant="secondary"
            icon={clip.copied === "created_key" ? "check" : "content_copy"}
            onClick={() => clip.copy(createdKey, "created_key")}
          >
            {clip.copied === "created_key" ? "Copied!" : "Copy"}
          </Button>
        </div>
        <Button onClick={() => (createdKey = null)} fullWidth>
          Done
        </Button>
      </div>
    </Modal>

    <!-- Enable Tunnel Modal -->
    <Modal
      isOpen={showEnableTunnelModal}
      title="Enable Tunnel"
      onClose={() => (showEnableTunnelModal = false)}
    >
      <div class="flex flex-col gap-4">
        <div class="bg-surface-2 border border-border-subtle rounded-lg p-4">
          <div class="flex items-start gap-3">
            <span class="material-symbols-outlined text-primary">cloud_upload</span>
            <div>
              <p class="text-sm text-text-main font-medium mb-1">
                Cloudflare Tunnel
              </p>
              <p class="text-sm text-text-muted">
                Expose your local 9Router to the internet. No port forwarding, no static IP needed. Share endpoint URL with your team or use it in Cursor, Cline, and other AI tools from anywhere.
              </p>
            </div>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3">
          {#each TUNNEL_BENEFITS as benefit (benefit.title)}
            <div class="flex flex-col items-center text-center p-3 rounded-lg bg-sidebar/50">
              <span class="material-symbols-outlined text-xl text-primary mb-1">{benefit.icon}</span>
              <p class="text-xs font-semibold">{benefit.title}</p>
              <p class="text-xs text-text-muted">{benefit.desc}</p>
            </div>
          {/each}
        </div>

        <p class="text-xs text-text-muted">
          Requires outbound port 7844 (TCP/UDP). Connection may take 10-30s.
        </p>

        <div class="flex gap-2">
          <Button onClick={handleEnableTunnel} fullWidth>
            Start Tunnel
          </Button>
          <Button onClick={() => (showEnableTunnelModal = false)} variant="ghost" fullWidth>Cancel</Button>
        </div>
      </div>
    </Modal>

    <!-- Disable Cloudflare Tunnel Modal -->
    <Modal
      isOpen={showDisableTunnelModal}
      title="Disable Tunnel"
      onClose={() => !tunnelLoading && (showDisableTunnelModal = false)}
    >
      <div class="flex flex-col gap-4">
        <p class="text-sm text-text-muted">The Cloudflare tunnel will be disconnected. Remote access via tunnel URL will stop working.</p>
        <div class="flex gap-2">
          <Button onClick={handleDisableTunnel} fullWidth disabled={tunnelLoading} variant="danger">
            {tunnelLoading ? "Disabling..." : "Disable"}
          </Button>
          <Button onClick={() => (showDisableTunnelModal = false)} variant="ghost" fullWidth disabled={tunnelLoading}>Cancel</Button>
        </div>
      </div>
    </Modal>

    <!-- Tailscale Modal -->
    <Modal
      isOpen={showTsModal}
      title="Tailscale Funnel"
      onClose={() => {
        if (!tsInstalling) {
          showTsModal = false;
          tsSudoPassword = "";
          tsStatus = null;
        }
      }}
    >
      <div class="flex flex-col gap-4">
        {#if tsInstalled === null}
          <p class="text-sm text-text-muted flex items-center gap-2">
            <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
            Checking...
          </p>
        {/if}

        {#if tsInstalled === false && !tsInstalling}
          <div class="flex flex-col gap-3">
            <p class="text-sm text-text-muted">Tailscale is not installed. Install it to enable Funnel.</p>
            <div class="flex gap-2">
              <Button onClick={handleInstallTailscale} fullWidth>
                Install Tailscale
              </Button>
              <Button onClick={() => (showTsModal = false)} variant="ghost" fullWidth>Cancel</Button>
            </div>
          </div>
        {/if}

        {#if tsInstalling}
          <div class="flex flex-col gap-2">
            <div class="flex items-center gap-2 text-sm text-text-muted">
              <span class="material-symbols-outlined animate-spin text-sm">progress_activity</span>
              Installing Tailscale...
            </div>
            {#if tsInstallLog.length > 0}
              <div bind:this={tsLogEl} class="bg-black/5 dark:bg-white/5 rounded p-2 max-h-40 overflow-y-auto font-mono text-xs text-text-muted">
                {#each tsInstallLog as line, i (i)}
                  <div>{line}</div>
                {/each}
              </div>
            {/if}
          </div>
        {/if}

        {#if tsInstalled === true && !tsInstalling}
          <div class="flex flex-col gap-3">
            <div class="flex items-center gap-2 text-sm text-green-600 dark:text-green-400">
              <span class="material-symbols-outlined text-[16px]">check_circle</span>
              Tailscale installed
            </div>
            <div class="flex gap-2">
              <Button onClick={() => handleConnectTailscale()} fullWidth>
                Connect
              </Button>
              <Button onClick={() => (showTsModal = false)} variant="ghost" fullWidth>Cancel</Button>
            </div>
          </div>
        {/if}

        {#if tsStatus}
          <StatusAlert status={tsStatus} />
        {/if}
      </div>
    </Modal>

    <!-- Disable Tailscale Modal -->
    <Modal
      isOpen={showDisableTsModal}
      title="Disable Tailscale"
      onClose={() => !tsLoading && (showDisableTsModal = false)}
    >
      <div class="flex flex-col gap-4">
        <p class="text-sm text-text-muted">Tailscale Funnel will be stopped. Remote access via Tailscale URL will stop working.</p>
        <div class="flex gap-2">
          <Button onClick={handleDisableTailscale} fullWidth disabled={tsLoading} variant="danger">
            {tsLoading ? "Disabling..." : "Disable"}
          </Button>
          <Button onClick={() => (showDisableTsModal = false)} variant="ghost" fullWidth disabled={tsLoading}>Cancel</Button>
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
