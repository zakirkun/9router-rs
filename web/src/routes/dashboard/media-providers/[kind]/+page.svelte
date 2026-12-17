<script>
  import { untrack } from "svelte";
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { Card, Badge, Button, Toggle, AddCustomEmbeddingModal } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import { MEDIA_PROVIDER_KINDS, AI_PROVIDERS, getProvidersByKind } from "$lib/shared/constants/providers";

  const COMBO_KINDS = new Set([]);
  const COMBO_BASE_NAMES = { image: "image-combo", tts: "tts-combo" };

  function getEffectiveStatus(conn) {
    const isCooldown = Object.entries(conn).some(
      ([k, v]) => k.startsWith("modelLock_") && v && new Date(v).getTime() > Date.now()
    );
    return conn.testStatus === "unavailable" && !isCooldown ? "active" : conn.testStatus;
  }

  let kind = $derived(page.params.kind);
  let kindConfig = $derived(MEDIA_PROVIDER_KINDS.find((k) => k.id === kind));
  let isEmbedding = $derived(kind === "embedding");
  let supportsCombo = $derived(COMBO_KINDS.has(kind));

  let connections = $state([]);
  let customNodes = $state([]);
  let combos = $state([]);
  let showAddCustomEmbedding = $state(false);

  $effect(() => {
    if (kind === "webSearch" || kind === "webFetch") {
      goto("/dashboard/media-providers/web", { replaceState: true });
    }
  });

  $effect(() => {
    const cfg = kindConfig;
    const emb = isEmbedding;
    const sup = supportsCombo;
    if (!cfg) return;
    untrack(() => {
      fetch("/api/providers", { cache: "no-store" })
        .then((r) => r.json())
        .then((d) => (connections = d.connections || []))
        .catch(() => {});
      if (emb) {
        fetch("/api/provider-nodes", { cache: "no-store" })
          .then((r) => r.json())
          .then((d) => (customNodes = (d.nodes || []).filter((n) => n.type === "custom-embedding")))
          .catch(() => {});
      }
      if (sup) {
        fetch("/api/combos", { cache: "no-store" })
          .then((r) => r.json())
          .then((d) => (combos = d.combos || []))
          .catch(() => {});
      }
    });
  });

  let providers = $derived(kindConfig ? getProvidersByKind(kind) : []);
  let kindCombos = $derived(combos.filter((c) => c.kind === kind));
  let customProviders = $derived(
    customNodes.map((n) => ({
      id: n.id,
      name: n.name || "Custom Embedding",
      color: "#6366F1",
      textIcon: "CE",
    }))
  );
  let allProviders = $derived([...providers, ...customProviders]);

  async function handleToggleProvider(providerId, newActive) {
    const providerConns = connections.filter((c) => c.provider === providerId);
    connections = connections.map((c) => (c.provider === providerId ? { ...c, isActive: newActive } : c));
    await Promise.allSettled(
      providerConns.map((c) =>
        fetch(`/api/providers/${c.id}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ isActive: newActive }),
        })
      )
    );
  }

  async function handleCreateCombo() {
    const base = COMBO_BASE_NAMES[kind] || `${kind}-combo`;
    let name = base;
    let i = 1;
    const existing = new Set(combos.map((c) => c.name));
    while (existing.has(name)) name = `${base}-${i++}`;
    const res = await fetch("/api/combos", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name, models: [], kind }),
    });
    if (res.ok) {
      const created = await res.json();
      goto(`/dashboard/media-providers/combo/${created.id}`);
    } else {
      const err = await res.json();
      alert(err.error || "Failed to create combo");
    }
  }
</script>

{#snippet providerCard(provider, isCustom)}
  {@const providerInfo = AI_PROVIDERS[provider.id]}
  {@const isNoAuth = !!providerInfo?.noAuth}
  {@const providerConns = connections.filter((c) => c.provider === provider.id)}
  {@const connected = providerConns.filter((c) => {
    const s = getEffectiveStatus(c);
    return s === "active" || s === "success";
  }).length}
  {@const errorCount = providerConns.filter((c) => {
    const s = getEffectiveStatus(c);
    return s === "error" || s === "expired" || s === "unavailable";
  }).length}
  {@const total = providerConns.length}
  {@const allDisabled = total > 0 && providerConns.every((c) => c.isActive === false)}

  <div class="group relative">
    <a href={`/dashboard/media-providers/${kind}/${provider.id}`} class="block">
      <Card
        padding="xs"
        class={`h-full hover:bg-black/[0.01] dark:hover:bg-white/[0.01] transition-colors cursor-pointer ${allDisabled ? "opacity-50" : ""}`}
      >
        <div class="flex min-w-0 items-center justify-between gap-3 pr-12">
          <div class="flex min-w-0 items-center gap-3">
            <div
              class="size-8 rounded-lg flex items-center justify-center shrink-0"
              style={`background-color: ${provider.color?.length > 7 ? provider.color : (provider.color ?? "#888") + "15"};`}
            >
              <ProviderIcon
                src={`/providers/${provider.id}.png`}
                alt={provider.name}
                size={30}
                className="object-contain rounded-lg max-w-[30px] max-h-[30px]"
                fallbackText={provider.textIcon || provider.id.slice(0, 2).toUpperCase()}
                fallbackColor={provider.color}
              />
            </div>
            <div class="min-w-0">
              <h3 class="font-semibold text-sm">{provider.name}</h3>
              <div class="flex items-center gap-2 mt-0.5 flex-wrap">
                {#if isCustom}
                  <Badge variant="default" size="sm">Custom</Badge>
                {/if}
                {#if isNoAuth}
                  <Badge variant="success" size="sm">Ready</Badge>
                {:else if allDisabled}
                  <Badge variant="default" size="sm">Disabled</Badge>
                {:else if total === 0}
                  <span class="text-xs text-text-muted">No connections</span>
                {:else}
                  {#if connected > 0}
                    <Badge variant="success" size="sm" dot>{connected} Connected</Badge>
                  {/if}
                  {#if errorCount > 0}
                    <Badge variant="error" size="sm" dot>{errorCount} Error</Badge>
                  {/if}
                  {#if connected === 0 && errorCount === 0}
                    <Badge variant="default" size="sm">{total} Added</Badge>
                  {/if}
                {/if}
              </div>
            </div>
          </div>
        </div>
      </Card>
    </a>
    {#if total > 0}
      <div class="absolute right-3 top-1/2 z-10 -translate-y-1/2 opacity-100 transition-opacity sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100">
        <Toggle
          size="sm"
          checked={!allDisabled}
          onChange={() => handleToggleProvider(provider.id, allDisabled)}
          title={allDisabled ? "Enable provider" : "Disable provider"}
        />
      </div>
    {/if}
  </div>
{/snippet}

{#if !kindConfig}
  <div class="text-text-muted text-sm py-12 text-center">Not found</div>
{:else}
  <div class="flex flex-col gap-6">
    {#if isEmbedding || supportsCombo}
      <div class="flex items-center justify-end gap-2">
        {#if supportsCombo}
          <Button size="sm" icon="add" onClick={handleCreateCombo}>Create Combo</Button>
        {/if}
        {#if isEmbedding}
          <Button size="sm" icon="add" onClick={() => (showAddCustomEmbedding = true)}>
            Add Custom Embedding
          </Button>
        {/if}
      </div>
    {/if}

    {#if supportsCombo && kindCombos.length > 0}
      <div class="flex flex-col gap-2">
        {#each kindCombos as combo (combo.id)}
          <a href={`/dashboard/media-providers/combo/${combo.id}`}>
            <Card padding="xs" class="hover:bg-black/[0.02] dark:hover:bg-white/[0.02] transition-colors cursor-pointer">
              <div class="flex min-w-0 items-center gap-3">
                <span class="material-symbols-outlined text-primary text-[18px]">layers</span>
                <code class="text-sm font-mono font-medium flex-1 truncate">{combo.name}</code>
                <div class="flex flex-wrap items-center gap-1 sm:shrink-0">
                  {#each combo.models.slice(0, 6) as entry, i (`${entry}-${i}`)}
                    {@const pid = typeof entry === "string" ? entry.split("/")[0] : ""}
                    {@const p = AI_PROVIDERS[pid]}
                    <div title={p?.name || entry} class="size-5 rounded flex items-center justify-center" style={`background-color: ${(p?.color ?? "#888")}15;`}>
                      <ProviderIcon
                        src={`/providers/${pid}.png`}
                        alt={p?.name || pid}
                        size={18}
                        className="object-contain rounded max-w-[18px] max-h-[18px]"
                        fallbackText={p?.textIcon || pid.slice(0, 2).toUpperCase()}
                        fallbackColor={p?.color}
                      />
                    </div>
                  {/each}
                  {#if combo.models.length > 6}
                    <span class="text-[10px] text-text-muted ml-1">+{combo.models.length - 6}</span>
                  {/if}
                </div>
                <span class="text-[11px] text-text-muted shrink-0">{combo.models.length}</span>
                <span class="material-symbols-outlined text-text-muted text-[16px]">chevron_right</span>
              </div>
            </Card>
          </a>
        {/each}
      </div>
    {/if}

    {#if allProviders.length === 0}
      <div class="text-center py-12 border border-dashed border-border rounded-xl text-text-muted text-sm">
        No providers support <strong>{kindConfig.label}</strong> yet.
      </div>
    {:else}
      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 gap-4">
        {#each providers as provider (provider.id)}
          {@render providerCard(provider, false)}
        {/each}
        {#each customProviders as provider (provider.id)}
          {@render providerCard(provider, true)}
        {/each}
      </div>
    {/if}

    {#if isEmbedding}
      <AddCustomEmbeddingModal
        isOpen={showAddCustomEmbedding}
        onClose={() => (showAddCustomEmbedding = false)}
        onCreated={(node) => {
          customNodes = [...customNodes, node];
          showAddCustomEmbedding = false;
        }}
      />
    {/if}
  </div>
{/if}
