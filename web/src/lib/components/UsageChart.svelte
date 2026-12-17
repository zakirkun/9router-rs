<script lang="ts">
  import { formatCompact, formatNumber, formatUsd } from '$lib/api';
  import type { UsageChartDay } from '$lib/types';

  let {
    data = [],
    metric = 'requests',
    height = 190
  }: {
    data: UsageChartDay[];
    metric?: 'requests' | 'cost' | 'tokens';
    height?: number;
  } = $props();

  let hoveredIdx = $state<number | null>(null);

  function valueOf(d: UsageChartDay): number {
    if (metric === 'cost') return d.cost || 0;
    if (metric === 'tokens') return (d.promptTokens || 0) + (d.completionTokens || 0);
    return d.requests || 0;
  }

  function formatVal(v: number): string {
    if (metric === 'cost') return formatUsd(v);
    if (metric === 'tokens') return formatCompact(v);
    return formatNumber(v);
  }

  let maxVal = $derived.by(() => {
    const vals = data.map(valueOf);
    const m = Math.max(0, ...vals);
    return m > 0 ? m : 1;
  });

  let hovered = $derived(hoveredIdx !== null ? data[hoveredIdx] ?? null : null);

  function shortDate(dateStr: string): string {
    if (dateStr.length >= 10) return dateStr.slice(5);
    return dateStr;
  }
</script>

{#if data.length === 0}
  <div
    class="flex flex-col items-center justify-center rounded-lg border border-dashed border-border bg-panel-subtle px-4 text-center"
    style="height: {height}px;"
  >
    <p class="text-sm font-medium text-ink-secondary">No daily traffic recorded yet</p>
    <p class="mt-1 text-xs text-subtle">
      Requests sent through <code class="font-mono">/v1/chat/completions</code> or
      <code class="font-mono">/v1/messages</code> will populate this timeline.
    </p>
  </div>
{:else}
  <div class="relative">
    <div class="mb-2 flex min-h-6 flex-wrap items-center justify-between gap-2 text-xs">
      {#if hovered}
        <div class="flex flex-wrap items-center gap-3 tnum">
          <span class="font-mono font-semibold text-ink">{hovered.date}</span>
          <span class="text-subtle">
            Requests: <strong class="text-ink">{formatNumber(hovered.requests)}</strong>
          </span>
          <span class="text-subtle">
            Tokens:
            <strong class="text-ink">
              {formatCompact((hovered.promptTokens || 0) + (hovered.completionTokens || 0))}
            </strong>
          </span>
          <span class="text-subtle">
            Spend: <strong class="text-accent">{formatUsd(hovered.cost)}</strong>
          </span>
        </div>
      {:else}
        <span class="text-subtle">Hover any bar to inspect daily requests, tokens, and spend</span>
      {/if}
      <span class="font-mono text-[11px] text-subtle tnum">Peak: {formatVal(maxVal)}</span>
    </div>

    <div
      class="relative flex items-end gap-1.5 rounded-lg border border-border bg-panel-subtle px-3 pt-4 pb-2"
      style="height: {height}px;"
      role="img"
      aria-label="Daily usage chart"
    >
      <!-- Subtle 50% horizontal guide -->
      <div
        class="pointer-events-none absolute right-3 left-3 border-t border-dashed border-border"
        style="bottom: 50%;"
      ></div>

      {#each data as day, i (day.date)}
        {@const val = valueOf(day)}
        {@const pct = Math.max(val > 0 ? 4 : 1, Math.round((val / maxVal) * 100))}
        <button
          type="button"
          class="group relative flex h-full min-w-0 flex-1 flex-col items-center justify-end gap-1.5 focus:outline-none"
          onmouseenter={() => (hoveredIdx = i)}
          onmouseleave={() => (hoveredIdx = null)}
          onfocus={() => (hoveredIdx = i)}
          onblur={() => (hoveredIdx = null)}
          aria-label="{day.date}: {formatVal(val)}"
        >
          <span class="flex w-full flex-1 items-end">
            <span
              class="w-full rounded-t-[4px] transition-all duration-150"
              class:bg-accent={hoveredIdx === i || hoveredIdx === null}
              class:opacity-90={hoveredIdx === null && val > 0}
              class:opacity-100={hoveredIdx === i}
              class:bg-border-strong={hoveredIdx !== null && hoveredIdx !== i}
              class:opacity-35={val === 0}
              style="height: {pct}%;"
            ></span>
          </span>
          <span
            class="w-full truncate text-center font-mono text-[10px] tnum"
            class:text-ink={hoveredIdx === i}
            class:font-semibold={hoveredIdx === i}
            class:text-subtle={hoveredIdx !== i}
          >
            {data.length <= 14 || i === 0 || i === data.length - 1 || i % Math.ceil(data.length / 7) === 0
              ? shortDate(day.date)
              : ''}
          </span>
        </button>
      {/each}
    </div>
  </div>
{/if}
