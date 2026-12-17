<script>
  import Card from "$lib/shared/components/Card.svelte";
  import { fmtCompactTokens } from "./tokenDisplay";

  const COLORS = ["#6366f1", "#14b8a6", "#f59e0b", "#ef4444", "#8b5cf6", "#06b6d4", "#10b981", "#f97316"];

  let { byProvider = null } = $props();

  let viewMode = $state("tokens");
  let hoveredIdx = $state(-1);
  let containerWidth = $state(420);

  let chartData = $derived.by(() => {
    if (!byProvider) return [];
    return Object.entries(byProvider)
      .map(([id, data]) => ({
        name: id,
        tokens: (data.promptTokens || 0) + (data.completionTokens || 0),
        requests: data.requests || 0,
      }))
      .filter((d) => d[viewMode] > 0)
      .sort((a, b) => b[viewMode] - a[viewMode]);
  });

  let fmt = $derived(viewMode === "tokens" ? fmtCompactTokens : String);
  let label = $derived(viewMode === "tokens" ? "Tokens" : "Requests");

  const H = 180;
  const PAD = { top: 8, right: 10, bottom: 26, left: 50 };
  let plotW = $derived(Math.max(120, containerWidth - PAD.left - PAD.right));
  let plotH = H - PAD.top - PAD.bottom;

  let maxVal = $derived.by(() => {
    const m = Math.max(...chartData.map((d) => d[viewMode]), 0);
    return m > 0 ? m * 1.1 : 1;
  });
  let yTicks = $derived([0, 0.25, 0.5, 0.75, 1].map((t) => maxVal * t));
</script>

<Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
  <div class="flex items-center justify-between gap-2">
    <span class="text-sm font-semibold text-text-muted uppercase tracking-wide">By Provider</span>
    <div class="grid grid-cols-2 items-center gap-1 rounded-full lg-inset p-1">
      <button
        type="button"
        aria-pressed={viewMode === "tokens"}
        onclick={() => (viewMode = "tokens")}
        class={`px-2.5 py-0.5 rounded-full text-xs font-medium transition-colors ${viewMode === "tokens" ? "bg-[#e56a4a] text-white shadow-sm" : "text-text-muted hover:text-text-main hover:bg-surface-2"}`}
      >
        Tokens
      </button>
      <button
        type="button"
        aria-pressed={viewMode === "requests"}
        onclick={() => (viewMode = "requests")}
        class={`px-2.5 py-0.5 rounded-full text-xs font-medium transition-colors ${viewMode === "requests" ? "bg-[#e56a4a] text-white shadow-sm" : "text-text-muted hover:text-text-main hover:bg-surface-2"}`}
      >
        Requests
      </button>
    </div>
  </div>

  {#if !chartData.length}
    <div class="h-44 flex items-center justify-center text-text-muted text-sm">No provider usage yet</div>
  {:else}
    <div class="relative w-full" bind:clientWidth={containerWidth} style="height: 180px;">
      <svg width="100%" height={H} viewBox={`0 0 ${containerWidth} ${H}`} class="overflow-visible text-text-main">
        {#each yTicks as val, idx (idx)}
          {@const y = PAD.top + plotH - (val / maxVal) * plotH}
          <line
            x1={PAD.left}
            x2={PAD.left + plotW}
            y1={y}
            y2={y}
            stroke="var(--color-border)"
            stroke-dasharray="3 3"
            stroke-opacity="0.6"
          />
          <text
            x={PAD.left - 6}
            y={y + 3}
            text-anchor="end"
            font-size="10"
            fill="currentColor"
            fill-opacity="0.5"
          >
            {fmt(Math.round(val))}
          </text>
        {/each}

        {#each chartData as d, i (d.name)}
          {@const slot = plotW / chartData.length}
          {@const barW = Math.min(48, Math.max(8, slot * 0.65))}
          {@const barH = Math.max(1, (d[viewMode] / maxVal) * plotH)}
          {@const x = PAD.left + slot * i + (slot - barW) / 2}
          {@const y = PAD.top + plotH - barH}
          <g
            onmouseenter={() => (hoveredIdx = i)}
            onmouseleave={() => (hoveredIdx = -1)}
            class="cursor-pointer"
          >
            <rect
              x={PAD.left + slot * i}
              y={PAD.top}
              width={slot}
              height={plotH}
              fill="transparent"
            />
            <rect
              {x}
              {y}
              width={barW}
              height={barH}
              rx="4"
              ry="4"
              fill={COLORS[i % COLORS.length]}
              fill-opacity={hoveredIdx === i ? 1 : 0.85}
            />
            <text
              x={PAD.left + slot * i + slot / 2}
              y={PAD.top + plotH + 16}
              text-anchor="middle"
              font-size="10"
              fill="currentColor"
              fill-opacity="0.6"
            >
              {d.name.length > 10 ? d.name.slice(0, 10) + "…" : d.name}
            </text>
          </g>
        {/each}
      </svg>

      {#if hoveredIdx >= 0 && chartData[hoveredIdx]}
        {@const item = chartData[hoveredIdx]}
        {@const slot = plotW / chartData.length}
        {@const leftPx = Math.min(Math.max(PAD.left + slot * (hoveredIdx + 0.5), 70), containerWidth - 110)}
        <div
          class="pointer-events-none absolute top-2 z-20 -translate-x-1/2 px-3 py-2"
          style={`left: ${leftPx}px; background-color: var(--color-surface); border: 1px solid var(--color-border); border-radius: 12px; box-shadow: var(--lg-shadow); font-size: 12px; color: var(--color-text-main);`}
        >
          <div class="font-medium mb-0.5">{item.name}</div>
          <div class="text-text-muted">{label}: <span class="font-mono text-text-main">{fmt(item[viewMode])}</span></div>
        </div>
      {/if}
    </div>
  {/if}
</Card>
