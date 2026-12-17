<script>
  import Card from "./Card.svelte";
  import Select from "./Select.svelte";
  import Badge from "./Badge.svelte";

  const NONE_PROXY_POOL_VALUE = "__none__";
  const STRATEGIES = [
    { value: "none", label: "None (single pool)" },
    { value: "round-robin", label: "Round-robin" },
    { value: "random", label: "Random" },
  ];

  let { providerId } = $props();

  let proxyPools = $state([]);
  let proxyPoolId = $state(NONE_PROXY_POOL_VALUE);
  let rotateStrategy = $state("none");
  let saving = $state(false);
  let savedFlash = $state(false);

  $effect(() => {
    const pid = providerId;
    let cancelled = false;
    Promise.all([
      fetch("/api/proxy-pools?isActive=true", { cache: "no-store" }).then((r) =>
        r.ok ? r.json() : { proxyPools: [] }
      ),
      fetch("/api/settings", { cache: "no-store" }).then((r) => (r.ok ? r.json() : {})),
    ])
      .then(([poolData, settingsData]) => {
        if (cancelled) return;
        proxyPools = poolData.proxyPools || [];
        const override = (settingsData.providerStrategies || {})[pid] || {};
        proxyPoolId = override.proxyPoolId || NONE_PROXY_POOL_VALUE;
        rotateStrategy = override.rotateStrategy || "none";
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  });

  async function save(poolId, strategy) {
    saving = true;
    try {
      const res = await fetch("/api/settings", { cache: "no-store" });
      const data = res.ok ? await res.json() : {};
      const current = data.providerStrategies || {};
      const override = { ...(current[providerId] || {}) };
      if (poolId === NONE_PROXY_POOL_VALUE) delete override.proxyPoolId;
      else override.proxyPoolId = poolId;
      if (strategy === "none") delete override.rotateStrategy;
      else override.rotateStrategy = strategy;
      const updated = { ...current };
      if (Object.keys(override).length === 0) delete updated[providerId];
      else updated[providerId] = override;
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerStrategies: updated }),
      });
      savedFlash = true;
      setTimeout(() => (savedFlash = false), 1500);
    } catch (e) {
      console.log("Save proxy config error:", e);
    } finally {
      saving = false;
    }
  }

  function handlePoolChange(newPoolId) {
    proxyPoolId = newPoolId;
    save(newPoolId, rotateStrategy);
  }

  function handleStrategyChange(newStrategy) {
    rotateStrategy = newStrategy;
    save(proxyPoolId, newStrategy);
  }

  let canRotate = $derived(proxyPools.length >= 2);
  let isRotation = $derived(rotateStrategy !== "none");
</script>

<Card>
  <div class="flex items-center gap-3 mb-4">
    <div class="inline-flex items-center justify-center w-10 h-10 rounded-full bg-green-500/10 text-green-500">
      <span class="material-symbols-outlined text-[20px]">lock_open</span>
    </div>
    <div class="flex-1">
      <p class="text-sm font-medium">No authentication required</p>
      <p class="text-xs text-text-muted">This provider is ready to use. Optionally route requests through a proxy pool to bypass IP-based limits.</p>
    </div>
    {#if savedFlash}
      <Badge variant="success" size="sm">Saved</Badge>
    {/if}
  </div>

  <Select
    label="Proxy Pool"
    value={proxyPoolId}
    onChange={(e) => handlePoolChange(e.target.value)}
    disabled={saving || isRotation}
    options={[
      { value: NONE_PROXY_POOL_VALUE, label: "None (direct)" },
      ...proxyPools.map((pool) => ({ value: pool.id, label: pool.name })),
    ]}
    hint={isRotation ? "Pool selector is ignored when rotation is active — all active pools are used." : undefined}
  />

  <div class="flex flex-col gap-2 mt-4">
    <label class="text-sm font-medium text-text-main">Rotation Strategy</label>
    <select
      value={rotateStrategy}
      onchange={(e) => handleStrategyChange(e.currentTarget.value)}
      disabled={saving}
      class="py-2 px-3 text-sm text-text-main bg-white dark:bg-white/5 border border-black/10 dark:border-white/10 rounded-md focus:ring-1 focus:ring-primary/30 focus:border-primary/50 focus:outline-none transition-all disabled:opacity-50"
    >
      {#each STRATEGIES as s (s.value)}
        <option value={s.value} disabled={s.value !== "none" && !canRotate}>
          {s.label}
        </option>
      {/each}
    </select>
    <p class="text-xs text-text-muted">
      {#if !canRotate}
        Need at least 2 active proxy pools for rotation.
      {:else if isRotation}
        {#if rotateStrategy === "round-robin"}
          Rotating through all {proxyPools.length} active pools in order. State is in-memory (resets on restart).
        {:else}
          Picking a random pool from {proxyPools.length} active pools each request.
        {/if}
      {:else}
        Uses the selected pool above. Set to Round-robin or Random to rotate across all active pools.
      {/if}
    </p>
  </div>
</Card>
