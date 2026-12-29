<script>
  import { onMount, onDestroy } from "svelte";
  import {
    fetchPublicStatus,
    formatCompactNumber,
    formatNumber,
    formatUsd,
  } from "$lib/shared/utils/publicStatus";

  let usage = $state(null);
  let loading = $state(true);
  let error = $state("");

  let pollTimer = null;
  let controller = null;

  async function load() {
    if (controller) controller.abort();
    const current = new AbortController();
    controller = current;
    try {
      const status = await fetchPublicStatus(current.signal);
      if (current.signal.aborted) return;
      usage = status?.usage ?? null;
      error = "";
    } catch (err) {
      if (err?.name === "AbortError") return;
      error = err instanceof Error ? err.message : "Unable to load usage summary";
    } finally {
      if (controller === current) controller = null;
      loading = false;
    }
  }

  onMount(() => {
    void load();
    pollTimer = setInterval(() => void load(), 30_000);
  });

  onDestroy(() => {
    if (controller) controller.abort();
    if (pollTimer) clearInterval(pollTimer);
  });
</script>

<section id="usage" class="border-t border-[#3a3a3a] bg-[#262626]/30 px-6 py-24" aria-label="Gateway usage insights">
  <div class="mx-auto grid max-w-7xl gap-12 lg:grid-cols-[1.05fr_0.95fr] lg:gap-20">
    <div>
      <h2 class="text-3xl font-bold text-white md:text-4xl">Usage at a glance</h2>
      <p class="mt-4 max-w-xl text-base leading-relaxed text-white/60">
        All-time totals recorded by this gateway, plus the busiest API key and organization.
        Only aggregate counters and display names are shown here - never raw keys or credentials.
      </p>

      <div class="mt-10">
        <div class="text-sm text-white/50">Total overall usage</div>
        {#if loading && !usage}
          <div class="mt-3 h-14 w-64 animate-pulse rounded-lg bg-white/10"></div>
          <div class="mt-6 grid grid-cols-2 gap-3 sm:grid-cols-4">
            {#each [1, 2, 3, 4] as idx (idx)}
              <div class="h-14 animate-pulse rounded-lg bg-white/5"></div>
            {/each}
          </div>
        {:else if error && !usage}
          <p class="mt-3 text-sm text-white/55">Usage summary is unavailable right now.</p>
        {:else}
          {@const total = usage ?? {}}
          <div class="mt-2 flex flex-wrap items-baseline gap-x-3 gap-y-1">
            <span class="text-5xl font-semibold tracking-tight text-white tabular-nums sm:text-6xl">
              {formatNumber(total.totalRequests ?? 0)}
            </span>
            <span class="text-lg text-white/55">requests</span>
          </div>

          <dl class="mt-8 grid grid-cols-2 gap-x-6 gap-y-5 border-t border-[#3a3a3a] pt-6 sm:grid-cols-4">
            <div>
              <dt class="text-xs text-white/45">Total tokens</dt>
              <dd class="mt-1 font-mono text-lg text-white tabular-nums" title={formatNumber(total.totalTokens ?? 0)}>
                {formatCompactNumber(total.totalTokens ?? 0)}
              </dd>
            </div>
            <div>
              <dt class="text-xs text-white/45">Input tokens</dt>
              <dd class="mt-1 font-mono text-lg text-white tabular-nums" title={formatNumber(total.totalPromptTokens ?? 0)}>
                {formatCompactNumber(total.totalPromptTokens ?? 0)}
              </dd>
            </div>
            <div>
              <dt class="text-xs text-white/45">Output tokens</dt>
              <dd class="mt-1 font-mono text-lg text-white tabular-nums" title={formatNumber(total.totalCompletionTokens ?? 0)}>
                {formatCompactNumber(total.totalCompletionTokens ?? 0)}
              </dd>
            </div>
            <div>
              <dt class="text-xs text-white/45">Recorded cost</dt>
              <dd class="mt-1 font-mono text-lg text-white tabular-nums">{formatUsd(total.totalCost ?? 0)}</dd>
            </div>
          </dl>
        {/if}
      </div>
    </div>

    <div class="flex flex-col justify-end">
      <div class="divide-y divide-[#3a3a3a] border-y border-[#3a3a3a]">
        <div class="py-6">
          <div class="flex items-center justify-between gap-4">
            <h3 class="text-sm font-semibold text-white">Top API key</h3>
            <span class="text-xs text-white/40">by requests</span>
          </div>
          {#if loading && !usage}
            <div class="mt-4 h-7 w-48 animate-pulse rounded bg-white/10"></div>
            <div class="mt-2 h-4 w-64 animate-pulse rounded bg-white/5"></div>
          {:else if usage?.topApiKey}
            {@const topKey = usage.topApiKey}
            <div class="mt-3 flex flex-wrap items-baseline justify-between gap-2">
              <p class="text-xl font-semibold text-white break-words">{topKey.label}</p>
              <p class="font-mono text-sm text-[#e56a4a] tabular-nums">{formatNumber(topKey.requests)} requests</p>
            </div>
            <p class="mt-2 text-sm text-white/50">
              {formatCompactNumber(topKey.totalTokens)} tokens · {formatUsd(topKey.cost)} recorded cost
            </p>
          {:else}
            <p class="mt-3 text-sm text-white/50">No API key usage recorded yet.</p>
          {/if}
        </div>

        <div class="py-6">
          <div class="flex items-center justify-between gap-4">
            <h3 class="text-sm font-semibold text-white">Top organization</h3>
            <span class="text-xs text-white/40">by requests</span>
          </div>
          {#if loading && !usage}
            <div class="mt-4 h-7 w-48 animate-pulse rounded bg-white/10"></div>
            <div class="mt-2 h-4 w-64 animate-pulse rounded bg-white/5"></div>
          {:else if usage?.topOrganization}
            {@const topOrg = usage.topOrganization}
            <div class="mt-3 flex flex-wrap items-baseline justify-between gap-2">
              <p class="text-xl font-semibold text-white break-words">{topOrg.label}</p>
              <p class="font-mono text-sm text-[#e56a4a] tabular-nums">{formatNumber(topOrg.requests)} requests</p>
            </div>
            <p class="mt-2 text-sm text-white/50">
              {formatCompactNumber(topOrg.totalTokens)} tokens · {formatUsd(topOrg.cost)} recorded cost
            </p>
          {:else}
            <p class="mt-3 text-sm text-white/50">No organization usage recorded yet.</p>
          {/if}
        </div>
      </div>

      <a
        href="/dashboard/usage"
        class="mt-6 inline-flex items-center gap-1.5 self-start text-sm font-semibold text-[#e56a4a] transition-colors hover:text-[#ff8a6b]"
      >
        <span>Open detailed usage</span>
        <span aria-hidden="true" class="material-symbols-outlined text-[16px]">arrow_forward</span>
      </a>
    </div>
  </div>
</section>
