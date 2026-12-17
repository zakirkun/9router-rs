<script>
  import { onMount } from "svelte";
  import { MITM_TOOLS } from "$lib/shared/constants/cliTools";
  import { getModelsByProviderId } from "$lib/shared/constants/models";
  import { isOpenAICompatibleProvider, isAnthropicCompatibleProvider } from "$lib/shared/constants/providers";
  import { MitmServerCard, MitmToolCard } from "../cli-tools/components/index.js";

  let connections = $state([]);
  let apiKeys = $state([]);
  let modelAliases = $state({});
  let cloudEnabled = $state(false);
  let expandedTool = $state(null);
  let mitmStatus = $state({ running: false, certExists: false, dnsStatus: {}, hasCachedPassword: false });

  async function fetchConnections() {
    try {
      const res = await fetch("/api/providers");
      if (res.ok) {
        const data = await res.json();
        connections = data.connections || [];
      }
    } catch { /* ignore */ }
  }

  async function fetchApiKeys() {
    try {
      const res = await fetch("/api/keys");
      if (res.ok) {
        const data = await res.json();
        apiKeys = data.keys || [];
      }
    } catch { /* ignore */ }
  }

  async function fetchAliases() {
    try {
      const res = await fetch("/api/models/alias");
      if (res.ok) {
        const data = await res.json();
        modelAliases = data.aliases || {};
      }
    } catch { /* ignore */ }
  }

  async function fetchCloudSettings() {
    try {
      const res = await fetch("/api/settings");
      if (res.ok) {
        const data = await res.json();
        cloudEnabled = data.cloudEnabled || false;
      }
    } catch { /* ignore */ }
  }

  onMount(() => {
    fetchConnections();
    fetchApiKeys();
    fetchAliases();
    fetchCloudSettings();
  });

  const activeProviders = $derived(connections.filter((c) => c.isActive !== false));
  const hasActiveProviders = $derived(
    activeProviders.some(
      (conn) =>
        getModelsByProviderId(conn.provider).length > 0 ||
        isOpenAICompatibleProvider(conn.provider) ||
        isAnthropicCompatibleProvider(conn.provider)
    )
  );

  const mitmTools = Object.entries(MITM_TOOLS);
</script>

<div class="flex w-full flex-col gap-6">
  <div class="flex items-start gap-2 px-3 py-2 rounded-[12px] bg-amber-500/10 border border-amber-500/30">
    <span aria-hidden="true" class="material-symbols-outlined text-[16px] text-amber-600 dark:text-amber-400 mt-0.5 shrink-0">warning</span>
    <p class="text-xs text-amber-600 dark:text-amber-300 leading-relaxed">
      MITM intercepts HTTPS traffic of IDE tools (Antigravity, GitHub Copilot, Kiro) via local CA to redirect requests to your providers. May violate ToS → account ban. Use at your own risk.
    </p>
  </div>

  <!-- MITM Server Card -->
  <MitmServerCard
    {apiKeys}
    {cloudEnabled}
    onStatusChange={(next) => (mitmStatus = next)}
  />

  <!-- Tool Cards -->
  <div class="grid gap-3 sm:gap-4">
    {#each mitmTools as [toolId, tool] (toolId)}
      <MitmToolCard
        {tool}
        isExpanded={expandedTool === toolId}
        onToggle={() => (expandedTool = expandedTool === toolId ? null : toolId)}
        serverRunning={mitmStatus.running}
        dnsActive={mitmStatus.dnsStatus?.[toolId] || false}
        hasCachedPassword={mitmStatus.hasCachedPassword || false}
        needsSudoPassword={mitmStatus.needsSudoPassword !== false}
        isWin={mitmStatus.isWin === true}
        {apiKeys}
        {activeProviders}
        {hasActiveProviders}
        {modelAliases}
        {cloudEnabled}
        onDnsChange={(data) => (mitmStatus = { ...mitmStatus, dnsStatus: data.dnsStatus ?? mitmStatus.dnsStatus })}
      />
    {/each}
  </div>
</div>
