<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import { useModelCaps } from "$lib/shared/hooks/useModelCaps.svelte.js";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch.js";

  const ENDPOINT = "/api/cli-tools/grok-build-settings";
  const MODEL_SLOT = "9router";
  const SUBAGENT_TYPES = [
    { id: "general-purpose", label: "General-purpose", help: "Implementation, testing, and full-capability delegated tasks" },
    { id: "explore", label: "Explore", help: "Read-only codebase research and investigation" },
    { id: "plan", label: "Plan", help: "Architecture and implementation planning" },
  ];

  let {
    tool,
    isExpanded,
    onToggle,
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

  const { getCaps } = useModelCaps();
  const getContextWindow = (model) => getCaps(model)?.contextWindow || null;

  let grokStatus = $state(untrack(() => initialStatus || null));
  let checking = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let selectedApiKey = $state(untrack(() => apiKeys?.[0]?.key || ""));
  let selectedModel = $state(untrack(() => initialStatus?.settings?.model?.model || ""));
  let subagentModels = $state(
    untrack(() =>
      Object.fromEntries(
        SUBAGENT_TYPES
          .map((type) => [type.id, initialStatus?.settings?.subagentModels?.[type.id]?.model])
          .filter(([, model]) => Boolean(model)),
      )
    )
  );
  let modelTarget = $state(null); // "main" or subagent type
  let modelAliases = $state({});
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");
  let hasFetchedStatus = untrack(() => Boolean(initialStatus));

  const configuredModel = $derived(grokStatus?.settings?.model);
  const currentBaseUrl = $derived(configuredModel?.base_url || "");
  const configStatus = $derived(
    !grokStatus?.installed
      ? null
      : !configuredModel?.base_url
        ? "not_configured"
        : matchKnownEndpoint(configuredModel.base_url, { tunnelPublicUrl, tailscaleUrl })
          ? "configured"
          : "other"
  );

  const hydrateForm = (status) => {
    const mainModel = status?.settings?.model?.model || "";
    const configuredSubagents = Object.fromEntries(
      SUBAGENT_TYPES
        .map((type) => [type.id, status?.settings?.subagentModels?.[type.id]?.model])
        .filter(([, model]) => Boolean(model)),
    );
    selectedModel = mainModel;
    subagentModels = configuredSubagents;
  };

  const fetchModelAliases = async () => {
    try {
      const res = await fetch("/api/models/alias");
      const data = await res.json();
      if (res.ok) modelAliases = data.aliases || {};
    } catch (error) {
      console.log("Error fetching model aliases:", error);
    }
  };

  const checkStatus = async ({ hydrate = false } = {}) => {
    checking = true;
    try {
      const res = await fetch(ENDPOINT);
      const status = await res.json();
      grokStatus = status;
      hasFetchedStatus = true;
      if (hydrate) hydrateForm(status);
    } catch (error) {
      grokStatus = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  $effect(() => {
    if (!isExpanded) return;
    let cancelled = false;
    const synchronize = async () => {
      if (!hasFetchedStatus) await checkStatus({ hydrate: true });
      if (!cancelled) await fetchModelAliases();
    };
    untrack(() => {
      synchronize();
    });
    return () => {
      cancelled = true;
    };
  });

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || (typeof window !== "undefined"
      ? window.location.origin.replace("://localhost", "://127.0.0.1")
      : "http://127.0.0.1:20128");
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const handleApply = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = selectedApiKey?.trim()
        || (apiKeys?.length > 0 ? apiKeys[0].key : null)
        || (!cloudEnabled ? "sk_9router" : null);
      const mappedSubagents = {};
      for (const type of SUBAGENT_TYPES) {
        const model = subagentModels[type.id]?.trim();
        if (model) mappedSubagents[type.id] = { model, contextWindow: getContextWindow(model) };
      }

      const res = await fetch(ENDPOINT, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: getEffectiveBaseUrl(),
          apiKey: keyToUse,
          model: selectedModel,
          contextWindow: getContextWindow(selectedModel),
          subagentModels: mappedSubagents,
        }),
      });
      const data = await res.json();
      if (res.ok) {
        // Remember the endpoint so it stays selectable next time
        rememberEndpoint(getEffectiveBaseUrl(), { tunnelPublicUrl, tailscaleUrl });
        message = { type: "success", text: "Main and subagent models applied successfully!" };
        checkStatus();
      } else {
        message = { type: "error", text: data.error || "Failed to apply settings" };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applying = false;
    }
  };

  const handleReset = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch(ENDPOINT, { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: "Settings reset successfully!" };
        selectedModel = "";
        subagentModels = {};
        checkStatus();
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
    if (modelTarget === "main") {
      selectedModel = model.value;
    } else if (modelTarget) {
      subagentModels = { ...subagentModels, [modelTarget]: model.value };
    }
    modelTarget = null;
  };

  const getManualConfigs = () => {
    const keyToUse = selectedApiKey?.trim()
      || (!cloudEnabled ? "sk_9router" : "<API_KEY_FROM_DASHBOARD>");
    const baseUrl = getEffectiveBaseUrl();
    const mainModel = selectedModel || "provider/model-id";
    const blocks = [
      `[models]\ndefault = "${MODEL_SLOT}"`,
      `[model.${MODEL_SLOT}]\nmodel = "${mainModel}"\nbase_url = "${baseUrl}"\nname = "9Router"\ndescription = "Routed via 9Router gateway"\napi_backend = "chat_completions"\napi_key = "${keyToUse}"\ncontext_window = ${getContextWindow(mainModel) || 200000}`,
    ];
    const mappings = [];
    for (const type of SUBAGENT_TYPES) {
      const model = subagentModels[type.id]?.trim();
      if (!model) continue;
      const slot = `${MODEL_SLOT}-${type.id}`;
      mappings.push(`${type.id} = "${slot}"`);
      blocks.push(`[model.${slot}]\nmodel = "${model}"\nbase_url = "${baseUrl}"\nname = "9Router ${type.id}"\ndescription = "Routed via 9Router gateway"\napi_backend = "chat_completions"\napi_key = "${keyToUse}"\ncontext_window = ${getContextWindow(model) || 200000}`);
    }
    if (mappings.length) blocks.splice(1, 0, `[subagents.models]\n${mappings.join("\n")}`);
    return [{ filename: "~/.grok/config.toml", content: `${blocks.join("\n\n")}\n` }];
  };
</script>

{#snippet modelField({ label, value, placeholder, onChange, onSelect, disabled, help = undefined })}
  <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr_auto] sm:items-center sm:gap-2">
    <div class="sm:text-right">
      <span class="text-xs font-semibold text-text-main sm:text-sm">{label}</span>
      {#if help}
        <p class="mt-0.5 text-[10px] leading-tight text-text-muted">{help}</p>
      {/if}
    </div>
    <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
    <div class="relative w-full min-w-0">
      <input
        type="text"
        {value}
        oninput={(event) => onChange(event.currentTarget.value)}
        {placeholder}
        class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
      />
      {#if value}
        <button
          type="button"
          onclick={() => onChange("")}
          class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
          title="Clear (inherit main model for subagents)"
        >
          <span class="material-symbols-outlined" style="font-size: 14px">close</span>
        </button>
      {/if}
    </div>
    <button
      type="button"
      onclick={onSelect}
      {disabled}
      class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${
        !disabled
          ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer"
          : "opacity-50 cursor-not-allowed border-border"
      }`}
    >
      Select
    </button>
  </div>
{/snippet}

<Card padding="xs" class="overflow-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        <img
          src={tool.image || "/providers/grok-cli.png"}
          alt={tool.name}
          width={32}
          height={32}
          class="size-8 object-contain rounded-lg"
          sizes="32px"
          onerror={(e) => { e.currentTarget.style.display = "none"; }}
          loading="lazy"
          decoding="async"
        />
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
        </div>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>expand_more</span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      {#if checking}
        <div class="flex items-center gap-2 text-text-muted"><span class="material-symbols-outlined animate-spin">progress_activity</span><span>Checking Grok Build...</span></div>
      {/if}

      {#if !checking && grokStatus && !grokStatus.installed}
        <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
          <div class="flex items-start gap-3">
            <span class="material-symbols-outlined text-yellow-500">warning</span>
            <div class="flex-1">
              <p class="font-medium text-yellow-600 dark:text-yellow-400">Grok Build not detected locally</p>
              <code class="block mt-2 p-2 bg-black/20 rounded text-xs font-mono">curl -fsSL https://x.ai/cli/install.sh | bash</code>
            </div>
          </div>
          <Button variant="secondary" size="sm" onclick={() => (showManualConfigModal = true)} class="w-full sm:w-auto"><span class="material-symbols-outlined text-[18px] mr-1">content_copy</span>Manual Config</Button>
        </div>
      {/if}

      {#if !checking && grokStatus?.installed}
        <div class="flex flex-col gap-2">
          {#if tool.notes?.length > 0}
            <div class="mb-2 flex flex-col gap-2">
              {#each tool.notes as note, index (index)}
                <div class={`flex items-start gap-2 rounded p-2 text-xs ${note.type === "warning" ? "bg-yellow-500/10 text-yellow-600 dark:text-yellow-400" : "bg-blue-500/10 text-blue-600 dark:text-blue-400"}`}>
                  <span class="material-symbols-outlined mt-0.5 text-[14px]">{note.type === "warning" ? "warning" : "info"}</span>
                  <span>{note.text}</span>
                </div>
              {/each}
            </div>
          {/if}
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <BaseUrlSelect value={customBaseUrl || getEffectiveBaseUrl()} onChange={(v) => (customBaseUrl = v)} requiresExternalUrl={tool.requiresExternalUrl} {tunnelEnabled} {tunnelPublicUrl} {tailscaleEnabled} {tailscaleUrl} currentUrl={currentBaseUrl} />
          </div>

          {#if configuredModel?.base_url}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">{configuredModel.base_url} · {configuredModel.model}{configuredModel.context_window ? ` · ${(configuredModel.context_window / 1000).toLocaleString()}K ctx` : ""}</span>
            </div>
          {/if}

          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(v) => (selectedApiKey = v)} {apiKeys} {cloudEnabled} />
          </div>

          {@render modelField({
            label: "Main Model",
            value: selectedModel,
            onChange: (v) => (selectedModel = v),
            placeholder: "provider/model-id",
            onSelect: () => (modelTarget = "main"),
            disabled: !hasActiveProviders,
          })}

          <div class="my-1 border-t border-border pt-3">
            <div class="mb-2 flex items-start gap-2">
              <span class="material-symbols-outlined text-primary text-[16px]">account_tree</span>
              <div>
                <p class="text-xs font-semibold text-text-main">Subagent model overrides</p>
                <p class="text-[10px] text-text-muted">Leave blank to inherit Main Model. Each override keeps its own context window.</p>
              </div>
            </div>
          </div>

          {#each SUBAGENT_TYPES as type (type.id)}
            {@render modelField({
              label: type.label,
              help: type.help,
              value: subagentModels[type.id] || "",
              onChange: (value) => (subagentModels = { ...subagentModels, [type.id]: value }),
              placeholder: `${selectedModel || "Main Model"} (inherit)`,
              onSelect: () => (modelTarget = type.id),
              disabled: !hasActiveProviders,
            })}
          {/each}
        </div>

        {#if message}
          <div class={`flex items-center gap-2 px-2 py-1.5 rounded text-xs ${message.type === "success" ? "bg-green-500/10 text-green-600" : "bg-red-500/10 text-red-600"}`}><span class="material-symbols-outlined text-[14px]">{message.type === "success" ? "check_circle" : "error"}</span><span>{message.text}</span></div>
        {/if}

        <div class="flex flex-col sm:flex-row sm:items-center gap-2">
          <Button variant="primary" size="md" onclick={handleApply} disabled={!selectedModel} loading={applying} class="w-full sm:w-auto"><span class="material-symbols-outlined text-[14px] mr-1">save</span>Apply</Button>
          <Button variant="secondary" size="md" onclick={handleReset} disabled={!grokStatus?.has9Router} loading={restoring} class="w-full sm:w-auto"><span class="material-symbols-outlined text-[14px] mr-1">restore</span>Reset</Button>
          <Button variant="ghost" size="md" onclick={() => (showManualConfigModal = true)} class="w-full sm:w-auto"><span class="material-symbols-outlined text-[14px] mr-1">content_copy</span>Manual Config</Button>
        </div>
      {/if}
    </div>
  {/if}

  {#if modelTarget}
    <ModelSelectModal
      isOpen={Boolean(modelTarget)}
      onClose={() => (modelTarget = null)}
      onSelect={handleModelSelect}
      selectedModel={modelTarget === "main" ? selectedModel : subagentModels[modelTarget] || ""}
      {activeProviders}
      {modelAliases}
      title={modelTarget === "main" ? "Select Main Model for Grok Build" : `Select ${SUBAGENT_TYPES.find((type) => type.id === modelTarget)?.label || "Subagent"} Model`}
    />
  {/if}

  <ManualConfigModal isOpen={showManualConfigModal} onClose={() => (showManualConfigModal = false)} title="Grok Build - Manual Configuration" configs={getManualConfigs()} />
</Card>
