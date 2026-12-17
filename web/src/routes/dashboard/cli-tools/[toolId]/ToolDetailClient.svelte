<script>
  import { onMount } from "svelte";
  import { CardSkeleton } from "$lib/shared/components";
  import { CLI_TOOLS } from "$lib/shared/constants/cliTools";
  import { getModelsByProviderId, PROVIDER_ID_TO_ALIAS } from "$lib/shared/constants/models";
  import {
    ClaudeToolCard, CodexToolCard, DroidToolCard, OpenClawToolCard,
    HermesToolCard, DefaultToolCard, OpenCodeToolCard, CoworkToolCard,
    ClineToolCard, KiloToolCard, DeepSeekTuiToolCard,
    JcodeToolCard, GrokBuildToolCard, GenericCliToolCard,
  } from "../components";

  const CLOUD_URL = import.meta.env.VITE_CLOUD_URL;

  let { toolId, machineId = "" } = $props();

  const tool = $derived(CLI_TOOLS[toolId]);
  let connections = $state([]);
  let loading = $state(true);
  let modelMappings = $state({});
  let cloudEnabled = $state(false);
  let tunnelEnabled = $state(false);
  let tunnelPublicUrl = $state("");
  let tailscaleEnabled = $state(false);
  let tailscaleUrl = $state("");
  let apiKeys = $state([]);

  onMount(() => {
    let mounted = true;
    (async () => {
      try {
        const [provRes, settingsRes, tunnelRes, keysRes] = await Promise.all([
          fetch("/api/providers"),
          fetch("/api/settings"),
          fetch("/api/tunnel/status"),
          fetch("/api/keys"),
        ]);
        if (!mounted) return;
        if (provRes.ok) {
          const data = await provRes.json();
          connections = data.connections || [];
        }
        if (settingsRes.ok) {
          const data = await settingsRes.json();
          cloudEnabled = data.cloudEnabled || false;
        }
        if (tunnelRes.ok) {
          const data = await tunnelRes.json();
          tunnelEnabled = !!(data.tunnel?.enabled || data.tunnel?.settingsEnabled);
          tunnelPublicUrl = data.tunnel?.publicUrl || "";
          tailscaleEnabled = !!(data.tailscale?.enabled || data.tailscale?.settingsEnabled);
          tailscaleUrl = data.tailscale?.tunnelUrl || "";
        }
        if (keysRes.ok) {
          const data = await keysRes.json();
          apiKeys = data.keys || [];
        }
      } catch (error) {
        console.log("Error loading tool data:", error);
      } finally {
        if (mounted) loading = false;
      }
    })();
    return () => {
      mounted = false;
    };
  });

  const getActiveProviders = () => connections.filter((c) => c.isActive !== false);

  const getAllAvailableModels = () => {
    const activeProviders = getActiveProviders();
    const models = [];
    const seenModels = new Set();
    activeProviders.forEach((conn) => {
      const alias = PROVIDER_ID_TO_ALIAS[conn.provider] || conn.provider;
      const providerModels = getModelsByProviderId(conn.provider);
      providerModels.forEach((m) => {
        const modelValue = `${alias}/${m.id}`;
        if (!seenModels.has(modelValue)) {
          seenModels.add(modelValue);
          models.push({ value: modelValue, label: `${alias}/${m.id}`, provider: conn.provider, alias, connectionName: conn.name, modelId: m.id });
        }
      });

      // openai/anthropic-compatible providers are registered with a random UUID (e.g.
      // "openai-compatible-chat-<uuid>") that has no entry in the static PROVIDER_MODELS
      // catalog, so `getModelsByProviderId` returns []. Routing still works because the
      // request path uses the connection's own model config, but `hasActiveProviders`
      // below would flip to false and disable the Apply button. Fall back to the
      // connection's own models so these providers are usable from CLI tool pages.
      if (providerModels.length === 0) {
        const prefix = conn.providerSpecificData?.prefix || alias;
        const fallbackModels = [];
        if (conn.defaultModel) fallbackModels.push({ id: conn.defaultModel, name: conn.defaultModel });
        (conn.providerSpecificData?.customModels || []).forEach((m) => {
          if (m?.id && !fallbackModels.some((f) => f.id === m.id)) fallbackModels.push({ id: m.id, name: m.name || m.id });
        });
        if (fallbackModels.length === 0 && conn.testStatus === "active") {
          // Provider is confirmed reachable but exposes no model info anywhere;
          // still let the user apply so they aren't stuck on a permanently disabled button.
          fallbackModels.push({ id: "model-id", name: `${prefix}/model-id` });
        }
        fallbackModels.forEach((m) => {
          const modelValue = `${prefix}/${m.id}`;
          if (!seenModels.has(modelValue)) {
            seenModels.add(modelValue);
            models.push({ value: modelValue, label: `${prefix}/${m.id}`, provider: conn.provider, alias: prefix, connectionName: conn.name, modelId: m.id });
          }
        });
      }
    });
    return models;
  };

  const handleModelMappingChange = (tId, alias, target) => {
    if (modelMappings[tId]?.[alias] === target) return;
    modelMappings = { ...modelMappings, [tId]: { ...modelMappings[tId], [alias]: target } };
  };

  const getBaseUrl = () => {
    if (tunnelEnabled && tunnelPublicUrl) return tunnelPublicUrl;
    if (cloudEnabled && CLOUD_URL) return CLOUD_URL;
    if (typeof window !== "undefined") return window.location.origin;
    return "http://localhost:20128";
  };

  const activeProviders = $derived(getActiveProviders());
  const availableModels = $derived(getAllAvailableModels());
  const hasActiveProviders = $derived(availableModels.length > 0);
  const commonProps = $derived({
    tool,
    isExpanded: true,
    onToggle: () => {},
    baseUrl: getBaseUrl(),
    apiKeys,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
  });
</script>

{#if !tool}
  <div class="mx-auto flex w-full max-w-5xl flex-col gap-4 px-1 sm:px-0">
    <a href="/dashboard/cli-tools" class="inline-flex items-center gap-1 text-sm text-text-muted hover:text-primary w-fit">
      <span class="material-symbols-outlined text-[18px]">arrow_back</span>
      Back to CLI Tools
    </a>
    <p class="text-sm text-text-muted">Tool not found or disabled.</p>
  </div>
{:else}
  <div class="mx-auto flex w-full max-w-5xl flex-col gap-4 px-1 sm:px-0">
    <a href="/dashboard/cli-tools" class="inline-flex items-center gap-1 text-sm text-text-muted hover:text-primary w-fit">
      <span class="material-symbols-outlined text-[18px]">arrow_back</span>
      Back to CLI Tools
    </a>
    <div class="flex flex-col gap-1">
      <h1 class="text-xl font-semibold text-text-main sm:text-2xl">{tool.name}</h1>
      <p class="text-sm text-text-muted">{tool.description}</p>
    </div>
    {#if loading}
      <CardSkeleton />
    {:else if toolId === "claude"}
      <ClaudeToolCard {...commonProps} {activeProviders} modelMappings={modelMappings[toolId] || {}} onModelMappingChange={(a, t) => handleModelMappingChange(toolId, a, t)} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "codex"}
      <CodexToolCard {...commonProps} {activeProviders} {cloudEnabled} />
    {:else if toolId === "opencode"}
      <OpenCodeToolCard {...commonProps} {activeProviders} {cloudEnabled} />
    {:else if toolId === "cowork"}
      <CoworkToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} cloudUrl={CLOUD_URL} {tunnelEnabled} {tunnelPublicUrl} {tailscaleEnabled} {tailscaleUrl} />
    {:else if toolId === "droid"}
      <DroidToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "openclaw"}
      <OpenClawToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "hermes"}
      <HermesToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "cline"}
      <ClineToolCard {...commonProps} {activeProviders} {cloudEnabled} />
    {:else if toolId === "kilo"}
      <KiloToolCard {...commonProps} {activeProviders} {cloudEnabled} />
    {:else if toolId === "deepseek-tui"}
      <DeepSeekTuiToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "jcode"}
      <JcodeToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "grok-build"}
      <GrokBuildToolCard {...commonProps} {activeProviders} {hasActiveProviders} {cloudEnabled} />
    {:else if toolId === "pi" || toolId === "omp" || toolId === "crush" || toolId === "forge" || toolId === "smelt" || toolId === "codewhale"}
      <GenericCliToolCard {...commonProps} {activeProviders} {cloudEnabled} />
    {:else}
      <DefaultToolCard {toolId} {...commonProps} {activeProviders} {cloudEnabled} {tunnelEnabled} />
    {/if}
  </div>
{/if}
