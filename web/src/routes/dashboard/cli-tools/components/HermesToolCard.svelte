<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint, readPresets } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";
  import { CLI_TOOLS } from "$lib/shared/constants/cliTools";

  const ENDPOINT = "/api/cli-tools/hermes-settings";
  const HERMES_ROLES = CLI_TOOLS.hermes?.roles || [];

  const STATUS_DOT = {
    configured: "bg-green-500",
    other: "bg-blue-500",
    not_configured: "bg-yellow-500",
  };
  const STATUS_LABEL = {
    configured: "Connected",
    other: "Other endpoint",
    not_configured: "Not configured",
  };

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl = undefined,
    hasActiveProviders = undefined,
    apiKeys,
    activeProviders,
    cloudEnabled,
    initialStatus = undefined,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
  } = $props();

  let hermesStatus = $state(untrack(() => initialStatus || null));
  let checking = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let selectedApiKey = $state("");
  let selectedModel = $state("");
  let roleModels = $state({});
  let modalTarget = $state("default");
  let modalOpen = $state(false);
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let profiles = $state([]);
  let activeProfile = $state("default");
  let applyingAll = $state(false);
  let copiedCommand = $state("");
  // Audio transcription via 9router: stt.provider "openai" + base_url override points
  // Hermes' speech-to-text at /v1/audio/transcriptions (per-profile, saved with Apply).
  let audioEnabled = $state(false);
  let sttModel = $state("");
  let hasInitializedModel = false;

  const currentBaseUrl = $derived(hermesStatus?.settings?.model?.base_url || "");

  const configStatus = $derived.by(() => {
    if (!hermesStatus?.installed) return null;
    const cfg = hermesStatus.settings?.model;
    if (!cfg?.base_url) return "not_configured";
    if (matchKnownEndpoint(cfg.base_url, { tunnelPublicUrl, tailscaleUrl })) return "configured";
    return "other";
  });

  // Same three-state rule as the header badge, evaluated per profile from the list payload.
  const profileStatus = (p) => {
    if (p.has9Router || (p.baseUrl && matchKnownEndpoint(p.baseUrl, { tunnelPublicUrl, tailscaleUrl }))) return "configured";
    if (p.baseUrl) return "other";
    return "not_configured";
  };

  $effect(() => {
    if (apiKeys?.length > 0 && !selectedApiKey) {
      selectedApiKey = apiKeys[0].key;
    }
  });

  $effect(() => {
    if (initialStatus) hermesStatus = initialStatus;
  });

  const fetchProfiles = async () => {
    try {
      const res = await fetch("/api/cli-tools/hermes-profiles");
      const data = await res.json();
      if (res.ok) profiles = data.profiles || [];
    } catch (error) {
      console.log("Error fetching hermes profiles:", error);
    }
  };

  $effect(() => {
    if (isExpanded) {
      untrack(() => {
        if (!hermesStatus) checkStatus();
        fetchModelAliases();
        fetchProfiles();
      });
    }
  });

  const fetchModelAliases = async () => {
    try {
      const res = await fetch("/api/models/alias");
      const data = await res.json();
      if (res.ok) modelAliases = data.aliases || {};
    } catch (error) {
      console.log("Error fetching model aliases:", error);
    }
  };

  $effect(() => {
    const currentStatus = hermesStatus;
    if (currentStatus?.installed && !hasInitializedModel) {
      hasInitializedModel = true;
      untrack(() => {
        const cfg = currentStatus.settings?.model;
        // Always reset both: stale values from the previously selected profile must not leak in.
        selectedModel = cfg?.default || "";
        const initial = {};
        if (currentStatus.settings?.delegation?.model) initial.delegation = currentStatus.settings.delegation.model;
        for (const [role, rcfg] of Object.entries(currentStatus.settings?.auxiliary || {})) {
          if (rcfg?.model) initial[role] = rcfg.model;
        }
        roleModels = initial;
        audioEnabled = !!currentStatus.has9RouterStt;
        sttModel = currentStatus.has9RouterStt ? currentStatus.settings?.stt?.model || "" : "";
      });
    }
  });

  const selectProfile = (name) => {
    if (name === activeProfile) return;
    activeProfile = name;
    hasInitializedModel = false;
    message = null;
    customBaseUrl = "";
    audioEnabled = false;
    sttModel = "";
    checkStatus(name);
  };

  const copyCommand = async (cmd) => {
    try {
      await navigator.clipboard.writeText(cmd);
      copiedCommand = cmd;
      setTimeout(() => (copiedCommand = ""), 2000);
    } catch (error) {
      console.log("Copy failed", error);
    }
  };

  const checkStatus = async (profile = activeProfile) => {
    checking = true;
    try {
      const res = await fetch(`${ENDPOINT}?profile=${encodeURIComponent(profile)}`);
      const data = await res.json();
      if (res.ok) {
        hermesStatus = data;
      } else {
        message = { type: "error", text: data.error || "Failed to load Hermes settings" };
        if (res.status === 404) {
          // Profile disappeared (e.g. deleted in another tab) — fall back to default.
          fetchProfiles();
          activeProfile = "default";
        }
      }
    } catch (error) {
      hermesStatus = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  const normalizeLocalhost = (url) => url.replace("://localhost", "://127.0.0.1");

  const getLocalBaseUrl = () => {
    if (typeof window !== "undefined") {
      return normalizeLocalhost(window.location.origin);
    }
    return "http://127.0.0.1:20128";
  };

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || getLocalBaseUrl();
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const getKeyToUse = () =>
    selectedApiKey?.trim()
      || (apiKeys?.length > 0 ? apiKeys[0].key : null)
      || (!cloudEnabled ? "sk_9router" : null);

  const profileLabel = (name) => (name === "default" ? "default profile" : `profile "${name}"`);

  const handleApply = async () => {
    applying = true;
    message = null;
    try {
      const res = await fetch(ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          profile: activeProfile,
          baseUrl: getEffectiveBaseUrl(),
          apiKey: getKeyToUse(),
          selections: [
            { role: "default", model: selectedModel },
            ...Object.entries(roleModels)
              .filter(([, model]) => model?.trim())
              .map(([role, model]) => ({ role, model: model.trim() })),
          ],
          // Always sent: Apply is also how the stt wiring gets turned off.
          audio: { enabled: audioEnabled, model: sttModel.trim() },
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: `Settings applied to ${profileLabel(activeProfile)}!` };
        checkStatus();
        fetchProfiles();
      } else {
        message = { type: "error", text: data.error || "Failed to apply settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applying = false;
    }
  };

  // Endpoint + API key across every profile. Each profile keeps its own model — only
  // profiles already routed through 9router are refreshed, the rest are reported.
  // The endpoint field mirrors whatever the active profile currently points at, so it can
  // hold a foreign provider URL (openrouter, ...) — propagating that to every profile would
  // be a mistake, hence the known-endpoint guard.
  const handleApplyAll = async () => {
    const endpoint = getEffectiveBaseUrl();
    const isKnown =
      matchKnownEndpoint(endpoint, { tunnelPublicUrl, tailscaleUrl })
      || readPresets().some((p) => (p.baseUrl || "").replace(/\/+$/, "") === endpoint.replace(/\/+$/, ""));
    if (!isKnown) {
      message = {
        type: "error",
        text: `"${endpoint}" is not a 9router endpoint. Select the local, tunnel, Tailscale or a saved 9router endpoint before applying to all profiles.`,
      };
      return;
    }

    applyingAll = true;
    message = null;
    try {
      const res = await fetch(ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          applyToAll: true,
          baseUrl: endpoint,
          apiKey: getKeyToUse(),
          model: selectedModel,
        }),
      });
      const data = await res.json();
      if (res.ok && data.bulk) {
        rememberEndpoint(endpoint, { tunnelPublicUrl, tailscaleUrl });
        const skipped = (data.results || []).filter((r) => r.status !== "updated");
        if (skipped.length === 0) {
          message = { type: "success", text: `Endpoint and API key applied to ${data.updated} profile(s).` };
        } else {
          const detail = skipped.map((r) => `${r.profile} — ${r.reason || r.status}`).join("; ");
          message = {
            type: data.updated > 0 ? "success" : "error",
            text: `Updated ${data.updated} profile(s), skipped ${skipped.length}: ${detail}`,
          };
        }
        fetchProfiles();
        checkStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to apply settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applyingAll = false;
    }
  };

  const handleReset = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch(ENDPOINT, {
        method: "DELETE",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ profile: activeProfile }),
      });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: `Settings reset for ${profileLabel(activeProfile)}!` };
        selectedModel = "";
        roleModels = {};
        audioEnabled = false;
        sttModel = "";
        checkStatus();
        fetchProfiles();
      } else {
        message = { type: "error", text: data.error || "Failed to reset settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      restoring = false;
    }
  };

  const handleModelSelect = (model) => {
    if (modalTarget === "stt") {
      sttModel = model.value;
    } else if (modalTarget === "default") {
      selectedModel = model.value;
    } else {
      roleModels = { ...roleModels, [modalTarget]: model.value };
    }
    modalOpen = false;
  };

  const openModelModal = (target) => {
    modalTarget = target;
    modalOpen = true;
  };

  const getManualConfigs = () => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");

    const base = getEffectiveBaseUrl();
    const homeDir = activeProfile === "default" ? "~/.hermes" : `~/.hermes/profiles/${activeProfile}`;
    const runHint = profiles.find((p) => p.name === activeProfile)?.command || "hermes";
    let yamlContent = `# Run this profile: ${runHint}\nmodel:\n  default: "${selectedModel || "provider/model-id"}"\n  provider: "custom"\n  base_url: "${base}"\n  api_key: \${OPENAI_API_KEY}\n`;
    if (roleModels.delegation?.trim()) {
      yamlContent += `delegation:\n  model: "${roleModels.delegation.trim()}"\n  provider: "custom"\n  base_url: "${base}"\n  api_key: \${OPENAI_API_KEY}\n`;
    }
    const auxRoles = Object.entries(roleModels).filter(([role, model]) => role !== "delegation" && model?.trim());
    if (auxRoles.length > 0) {
      yamlContent += `auxiliary:\n${auxRoles.map(([role, model]) =>
        `  ${role}:\n    provider: "custom"\n    model: "${model.trim()}"\n    base_url: "${base}"\n    api_key: \${OPENAI_API_KEY}\n`
      ).join("")}`;
    }
    if (audioEnabled && sttModel.trim()) {
      yamlContent += `stt:\n  enabled: true\n  provider: "openai"\n  openai:\n    model: "${sttModel.trim()}"\n    base_url: "${base}"\n    api_key: \${OPENAI_API_KEY}\n`;
    }
    const envContent = `OPENAI_API_KEY=${keyToUse}\n`;

    return [
      { filename: `${homeDir}/config.yaml`, content: yamlContent },
      { filename: `${homeDir}/.env`, content: envContent },
    ];
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img src="/providers/hermes.png" alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
      </div>
      <div class="min-w-0">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if configStatus === "configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-green-500/10 text-green-600 dark:text-green-400 rounded-full">Connected</span>
          {/if}
          {#if configStatus === "not_configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-yellow-500/10 text-yellow-600 dark:text-yellow-400 rounded-full">Not configured</span>
          {/if}
          {#if configStatus === "other"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-blue-500/10 text-blue-600 dark:text-blue-400 rounded-full">Other</span>
          {/if}
          {#if activeProfile !== "default"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-brand-500/10 text-primary rounded-full font-mono" title="Hermes profile shown below">{activeProfile}</span>
          {/if}
        </div>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>expand_more</span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      {#if checking}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking Hermes Agent...</span>
        </div>
      {/if}

      {#if !checking && hermesStatus && !hermesStatus.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">Hermes Agent not detected locally</p>
                <p class="text-sm text-text-muted">Install: curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh | bash</p>
              </div>
            </div>
            <div class="flex flex-col sm:flex-row sm:items-center gap-2 pl-0 sm:pl-9">
              <Button variant="secondary" size="sm" onclick={() => (showManualConfigModal = true)} class="w-full sm:w-auto !bg-yellow-500/20 !border-yellow-500/40 !text-yellow-700 dark:!text-yellow-300 hover:!bg-yellow-500/30">
                <span class="material-symbols-outlined text-[18px] mr-1">content_copy</span>
                Manual Config
              </Button>
            </div>
          </div>
        </div>
      {/if}

      {#if !checking && hermesStatus?.installed}
        {#if profiles.length > 1}
          {@const currentCmd = profiles.find((p) => p.name === activeProfile)?.command || "hermes"}
          <div class="flex flex-col gap-1.5">
            <div class="flex flex-wrap items-center gap-1.5">
              <span class="text-xs font-semibold text-text-main mr-1">Profile</span>
              {#each profiles as p (p.name)}
                {@const active = p.name === activeProfile}
                {@const status = profileStatus(p)}
                <button
                  onclick={() => selectProfile(p.name)}
                  title={p.isDefault ? `Default profile — ${STATUS_LABEL[status]}` : `${p.command} — ${STATUS_LABEL[status]}`}
                  class={`flex items-center gap-1.5 h-9 rounded-full px-3 border text-xs transition-colors ${
                    active
                      ? "border-brand-500 bg-brand-500/10 text-primary cursor-pointer"
                      : "bg-surface border-border text-text-muted hover:text-text-main hover:border-border-hover cursor-pointer"
                  }`}
                >
                  <span class={`size-1.5 rounded-full shrink-0 ${STATUS_DOT[status]}`}></span>
                  <span class="font-medium">{p.displayName || p.name}</span>
                  {#if p.displayName && !p.isDefault}
                    <span class="font-mono text-[10px] opacity-60">{p.name}</span>
                  {/if}
                </button>
              {/each}
            </div>
            <div class="flex items-center gap-2 text-xs text-text-muted">
              <span class="material-symbols-outlined text-[14px]">terminal</span>
              <code class="px-1.5 py-0.5 bg-surface/60 rounded font-mono text-[11px]">
                {currentCmd}
              </code>
              <button
                onclick={() => copyCommand(currentCmd)}
                class={`p-0.5 rounded transition-colors ${
                  copiedCommand === currentCmd
                    ? "text-green-600"
                    : "text-text-muted hover:text-text-main"
                }`}
                title="Copy command"
              >
                <span class="material-symbols-outlined text-[14px]">
                  {copiedCommand === currentCmd ? "check" : "content_copy"}
                </span>
              </button>
              <span class="hidden sm:inline">— every profile runs as its own agent with its own model.</span>
            </div>
          </div>
        {/if}

        <div class="flex flex-col gap-2">
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <BaseUrlSelect
              value={customBaseUrl || getEffectiveBaseUrl()}
              onChange={(v) => (customBaseUrl = v)}
              requiresExternalUrl={tool.requiresExternalUrl}
              {tunnelEnabled}
              {tunnelPublicUrl}
              {tailscaleEnabled}
              {tailscaleUrl}
              currentUrl={currentBaseUrl}
            />
          </div>

          {#if hermesStatus?.settings?.model?.base_url}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {hermesStatus.settings.model.base_url}
              </span>
            </div>
          {/if}

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Default Model</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <div class="relative w-full min-w-0">
              <input type="text" value={selectedModel} oninput={(e) => (selectedModel = e.currentTarget.value)} placeholder="provider/model-id" class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25" />
              {#if selectedModel}
                <button onclick={() => (selectedModel = "")} class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500" title="Clear"><span class="material-symbols-outlined" style="font-size: 14px">close</span></button>
              {/if}
            </div>
            <button onclick={() => openModelModal("default")} disabled={!hasActiveProviders} class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${hasActiveProviders ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>Select</button>
          </div>

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Audio STT</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <label class="flex items-center gap-2 text-xs text-text-muted cursor-pointer" title="Route Hermes voice & audio transcription through 9router's /v1/audio/transcriptions — usage is tracked on this instance">
              <input type="checkbox" checked={audioEnabled} onchange={(e) => (audioEnabled = e.currentTarget.checked)} class="w-3.5 h-3.5 accent-primary cursor-pointer shrink-0" />
              <span>Transcribe voice &amp; audio via 9router (per-profile)</span>
            </label>
            <span></span>
          </div>

          {#if audioEnabled}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">STT Model</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <div class="relative w-full min-w-0">
                <input type="text" value={sttModel} oninput={(e) => (sttModel = e.currentTarget.value)} placeholder="provider/whisper-model-id" class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25" />
                {#if sttModel}
                  <button onclick={() => (sttModel = "")} class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500" title="Clear"><span class="material-symbols-outlined" style="font-size: 14px">close</span></button>
                {/if}
              </div>
              <button onclick={() => openModelModal("stt")} disabled={!hasActiveProviders} class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${hasActiveProviders ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}>Select</button>
            </div>
          {/if}

          <details class="group">
            <summary class="cursor-pointer select-none text-xs font-semibold text-text-main hover:text-primary transition-colors">
              <span class="material-symbols-outlined align-middle text-[16px] text-text-muted group-open:rotate-90 transition-transform">chevron_right</span>
              Model Roles (optional)
            </summary>
            <div class="mt-2 flex flex-col gap-1.5">
              {#each HERMES_ROLES as role (role.id)}
                <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
                  <span class="truncate text-xs font-medium text-text-muted sm:text-right" title={role.label}>{role.label}</span>
                  <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
                  <div class="relative w-full min-w-0">
                    <input
                      type="text"
                      value={roleModels[role.id] || ""}
                      oninput={(e) => (roleModels = { ...roleModels, [role.id]: e.currentTarget.value })}
                      placeholder="inherit default"
                      class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                    />
                    {#if roleModels[role.id]}
                      <button
                        onclick={() => (roleModels = { ...roleModels, [role.id]: "" })}
                        class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                        title="Clear"
                      >
                        <span class="material-symbols-outlined" style="font-size: 14px">close</span>
                      </button>
                    {/if}
                  </div>
                  <button
                    onclick={() => openModelModal(role.id)}
                    disabled={!hasActiveProviders}
                    class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${hasActiveProviders ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer" : "opacity-50 cursor-not-allowed border-border"}`}
                  >
                    Select
                  </button>
                </div>
              {/each}
              <p class="text-xs text-text-muted">Empty roles inherit the default model.</p>
            </div>
          </details>
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}>
            <span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span>
            <span>{message.text}</span>
          </div>
        {/if}

        <div class="flex flex-col sm:flex-row sm:items-center gap-2">
          <Button variant="primary" size="md" onclick={handleApply} disabled={!selectedModel || (audioEnabled && !sttModel.trim())} title={audioEnabled && !sttModel.trim() ? "Select an STT model first" : undefined} loading={applying} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply
          </Button>
          {#if profiles.length > 1}
            <Button
              variant="secondary"
              size="sm"
              onclick={handleApplyAll}
              loading={applyingAll}
              title="Set the endpoint and API key on every profile that routes through 9router. Each profile keeps its own model."
              class="w-full sm:w-auto"
            >
              <span class="material-symbols-outlined text-[14px] mr-1">groups</span>Apply to All Profiles
            </Button>
          {/if}
          <Button variant="secondary" size="md" onclick={handleReset} disabled={!hermesStatus?.has9Router && !hermesStatus?.has9RouterStt} loading={restoring} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset
          </Button>
          <Button variant="ghost" size="md" onclick={() => (showManualConfigModal = true)} class="w-full sm:w-auto">
            <span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config
          </Button>
        </div>
      {/if}
    </div>
  {/if}

  {#if modalOpen}
    <ModelSelectModal
      isOpen={modalOpen}
      onClose={() => (modalOpen = false)}
      onSelect={handleModelSelect}
      selectedModel={modalTarget === "stt" ? sttModel : modalTarget === "default" ? selectedModel : roleModels[modalTarget] || ""}
      {activeProviders}
      {modelAliases}
      kindFilter={modalTarget === "stt" ? "stt" : undefined}
      title={modalTarget === "stt" ? "Select STT Model — audio transcription via 9router" : `Select Model for Hermes Agent${modalTarget !== "default" ? ` — ${HERMES_ROLES.find((r) => r.id === modalTarget)?.label || modalTarget}` : ""}`}
    />
  {/if}

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title="Hermes Agent - Manual Configuration"
    configs={getManualConfigs()}
  />
</Card>
