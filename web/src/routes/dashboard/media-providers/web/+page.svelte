<script>
  import { untrack } from "svelte";
  import { goto } from "$app/navigation";
  import { Card, Badge, Button, Toggle } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import { AI_PROVIDERS, getProvidersByKind } from "$lib/shared/constants/providers";

  function getEffectiveStatus(conn) {
    const isCooldown = Object.entries(conn).some(
      ([k, v]) => k.startsWith("modelLock_") && v && new Date(v).getTime() > Date.now()
    );
    return conn.testStatus === "unavailable" && !isCooldown ? "active" : conn.testStatus;
  }

  let connections = $state([]);
  let combos = $state([]);

  async function fetchAll() {
    try {
      const [connsRes, combosRes] = await Promise.all([
        fetch("/api/providers", { cache: "no-store" }),
        fetch("/api/combos", { cache: "no-store" }),
      ]);
      if (connsRes.ok) connections = (await connsRes.json()).connections || [];
      if (combosRes.ok) combos = (await combosRes.json()).combos || [];
    } catch {
      /* noop */
    }
  }

  $effect(() => {
    untrack(() => {
      fetchAll();
    });
  });

  const searchProviders = getProvidersByKind("webSearch");
  const fetchProviders = getProvidersByKind("webFetch");
  let searchCombos = $derived(combos.filter((c) => c.kind === "webSearch"));
  let fetchCombos = $derived(combos.filter((c) => c.kind === "webFetch"));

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

  async function handleCreateCombo(kind) {
    const base = kind === "webSearch" ? "search-combo" : "fetch-combo";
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

{#snippet providerCard(provider, kind)}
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
        <div class="flex min-w-0 items-center gap-3 pr-12">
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
          <div>
            <h3 class="font-semibold text-sm">{provider.name}</h3>
            <div class="flex items-center gap-2 mt-0.5 flex-wrap">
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

{#snippet section(title, icon, kind, list, sectionCombos)}
  <div>
    <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between mb-3">
      <div class="flex flex-wrap items-center gap-2">
        <span class="material-symbols-outlined text-primary">{icon}</span>
        <h2 class="text-base font-semibold">{title}</h2>
        <span class="text-xs text-text-muted">({list.length} providers · {sectionCombos.length} combos)</span>
      </div>
      <Button size="sm" icon="add" onClick={() => handleCreateCombo(kind)}>Create Combo</Button>
    </div>

    {#if sectionCombos.length > 0}
      <div class="mb-4">
        <div class="flex flex-col gap-2">
          {#each sectionCombos as combo (combo.id)}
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
      </div>
    {/if}

    {#if list.length === 0}
      <div class="text-center py-8 border border-dashed border-border rounded-xl text-text-muted text-sm">
        No providers.
      </div>
    {:else}
      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4 gap-4">
        {#each list as p (p.id)}
          {@render providerCard(p, kind)}
        {/each}
      </div>
    {/if}
  </div>
{/snippet}

<div class="flex flex-col gap-8">
  {@render section("Web Search", "search", "webSearch", searchProviders, searchCombos)}

  <div class="border-t border-border"></div>

  {@render section("Web Fetch", "travel_explore", "webFetch", fetchProviders, fetchCombos)}
</div>
