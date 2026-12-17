<script>
  import { untrack } from "svelte";
  import Card from "$lib/shared/components/Card.svelte";
  import { fmtCompactTokens } from "./tokenDisplay";

  const fmtCost = (n) => `$${(n || 0).toFixed(4)}`;
  const fmtRequests = (n) => String(n || 0);

  const VIEW_MODES = [
    { value: "tokens", label: "Tokens" },
    { value: "requests", label: "Requests" },
    { value: "cost", label: "Cost" },
  ];

  const VIEW_CONFIG = {
    tokens: { dataKey: "tokens", color: "#6366f1", gradId: "gradTokens", formatter: fmtCompactTokens, label: "Tokens" },
    requests: { dataKey: "requests", color: "#14b8a6", gradId: "gradRequests", formatter: fmtRequests, label: "Requests" },
    cost: { dataKey: "cost", color: "#f59e0b", gradId: "gradCost", formatter: fmtCost, label: "Cost" },
  };

  let { period = "7d" } = $props();

  let data = $state([]);
  let loading = $state(true);
  let viewMode = $state("tokens");
  let hoveredIdx = $state(-1);
  let containerWidth = $state(600);

  async function fetchData(p) {
    loading = true;
    try {
      const res = await fetch(`/api/usage/chart?period=${p}`);
      if (res.ok) {
        data = await res.json();
      }
    } catch (e) {
      console.error("Failed to fetch chart data:", e);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    const p = period;
    untrack(() => {
      fetchData(p);
    });
  });

  let cfg = $derived(VIEW_CONFIG[viewMode]);
  let hasData = $derived(data.some((d) => (d[cfg.dataKey] || 0) > 0));

  const H = 220;
  const PAD = { top: 10, right: 12, bottom: 26, left: 54 };
  let plotW = $derived(Math.max(140, containerWidth - PAD.left - PAD.right));
  let plotH = H - PAD.top - PAD.bottom;

  let maxVal = $derived.by(() => {
    const m = Math.max(...data.map((d) => Number(d[cfg.dataKey]) || 0), 0);
    return m > 0 ? m * 1.1 : 1;
  });
  let yTicks = $derived([0, 0.25, 0.5, 0.75, 1].map((t) => maxVal * t));

  let points = $derived.by(() => {
    if (!data.length) return [];
    const n = data.length;
    return data.map((d, i) => {
      const val = Number(d[cfg.dataKey]) || 0;
      const x = n === 1 ? PAD.left + plotW / 2 : PAD.left + (i / (n - 1)) * plotW;
      const y = PAD.top + plotH - (val / maxVal) * plotH;
      return { x, y, val, label: d.label || "" };
    });
  });

  function smoothLinePath(pts) {
    if (pts.length === 0) return "";
    if (pts.length === 1) return `M ${pts[0].x} ${pts[0].y}`;
    let d = `M ${pts[0].x} ${pts[0].y}`;
    for (let i = 0; i < pts.length - 1; i++) {
      const p0 = pts[i];
      const p1 = pts[i + 1];
      const cx = (p0.x + p1.x) / 2;
      d += ` C ${cx} ${p0.y}, ${cx} ${p1.y}, ${p1.x} ${p1.y}`;
    }
    return d;
  }

  let linePath = $derived(smoothLinePath(points));
  let areaPath = $derived.by(() => {
    if (!points.length) return "";
    const baseY = PAD.top + plotH;
    return `${linePath} L ${points[points.length - 1].x} ${baseY} L ${points[0].x} ${baseY} Z`;
  });

  let xTickIndices = $derived.by(() => {
    const n = points.length;
    if (n <= 6) return points.map((_, i) => i);
    const step = Math.ceil((n - 1) / 5);
    const idxs = [];
    for (let i = 0; i < n; i += step) idxs.push(i);
    if (idxs[idxs.length - 1] !== n - 1) idxs.push(n - 1);
    return idxs;
  });

  function handleMouseMove(e) {
    if (!points.length) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    let best = 0;
    let bestDist = Infinity;
    for (let i = 0; i < points.length; i++) {
      const dist = Math.abs(points[i].x - mx);
      if (dist < bestDist) {
        bestDist = dist;
        best = i;
      }
    }
    hoveredIdx = best;
  }
</script>

<Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
  <div
    class="grid w-full items-center gap-1 rounded-full lg-inset p-1 sm:w-auto sm:self-start"
    style={`grid-template-columns: repeat(${VIEW_MODES.length}, minmax(0, 1fr));`}
  >
    {#each VIEW_MODES as m (m.value)}
      <button
        type="button"
        aria-pressed={viewMode === m.value}
        onclick={() => (viewMode = m.value)}
        class={`px-3 py-1 rounded-full text-sm font-medium transition-colors ${viewMode === m.value ? "bg-[#e56a4a] text-white shadow-sm" : "text-text-muted hover:text-text-main hover:bg-surface-2"}`}
      >
        {m.label}
      </button>
    {/each}
  </div>

  {#if loading}
    <div class="h-48 flex items-center justify-center text-text-muted text-sm">Loading...</div>
  {:else if !hasData}
    <div class="h-48 flex items-center justify-center text-text-muted text-sm">No data for this period</div>
  {:else}
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="relative w-full"
      bind:clientWidth={containerWidth}
      style="height: 220px;"
      onmousemove={handleMouseMove}
      onmouseleave={() => (hoveredIdx = -1)}
    >
      <svg width="100%" height={H} viewBox={`0 0 ${containerWidth} ${H}`} class="overflow-visible text-text-main">
        <defs>
          <linearGradient id="gradTokens" x1="0" y1="0" x2="0" y2="1">
            <stop offset="5%" stop-color="#6366f1" stop-opacity="0.25" />
            <stop offset="95%" stop-color="#6366f1" stop-opacity="0" />
          </linearGradient>
          <linearGradient id="gradRequests" x1="0" y1="0" x2="0" y2="1">
            <stop offset="5%" stop-color="#14b8a6" stop-opacity="0.25" />
            <stop offset="95%" stop-color="#14b8a6" stop-opacity="0" />
          </linearGradient>
          <linearGradient id="gradCost" x1="0" y1="0" x2="0" y2="1">
            <stop offset="5%" stop-color="#f59e0b" stop-opacity="0.25" />
            <stop offset="95%" stop-color="#f59e0b" stop-opacity="0" />
          </linearGradient>
        </defs>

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
            {cfg.formatter(viewMode === "cost" ? val : Math.round(val))}
          </text>
        {/each}

        {#each xTickIndices as i (i)}
          {@const p = points[i]}
          <line
            x1={p.x}
            x2={p.x}
            y1={PAD.top}
            y2={PAD.top + plotH}
            stroke="var(--color-border)"
            stroke-dasharray="3 3"
            stroke-opacity="0.6"
          />
          <text
            x={p.x}
            y={PAD.top + plotH + 16}
            text-anchor="middle"
            font-size="10"
            fill="currentColor"
            fill-opacity="0.5"
          >
            {p.label}
          </text>
        {/each}

        <path d={areaPath} fill={`url(#${cfg.gradId})`} />
        <path d={linePath} fill="none" stroke={cfg.color} stroke-width="2" />

        {#if hoveredIdx >= 0 && points[hoveredIdx]}
          {@const p = points[hoveredIdx]}
          <line
            x1={p.x}
            x2={p.x}
            y1={PAD.top}
            y2={PAD.top + plotH}
            stroke="var(--color-border)"
            stroke-width="1"
          />
          <circle cx={p.x} cy={p.y} r="4" fill={cfg.color} stroke="var(--color-surface)" stroke-width="1.5" />
        {/if}
      </svg>

      {#if hoveredIdx >= 0 && points[hoveredIdx]}
        {@const p = points[hoveredIdx]}
        {@const leftPx = Math.min(Math.max(p.x, 70), containerWidth - 110)}
        <div
          class="pointer-events-none absolute top-2 z-20 -translate-x-1/2 px-3 py-2"
          style={`left: ${leftPx}px; background-color: var(--color-surface); border: 1px solid var(--color-border); border-radius: 12px; box-shadow: var(--lg-shadow); font-size: 12px; color: var(--color-text-main);`}
        >
          <div class="font-medium mb-0.5">{p.label}</div>
          <div class="text-text-muted">{cfg.label}: <span class="font-mono text-text-main">{cfg.formatter(p.val)}</span></div>
        </div>
      {/if}
    </div>
  {/if}
</Card>
