<script>
  import { onMount } from "svelte";
  import { Card, Button } from "$lib/shared/components";

  const fmtTokens = (n) => {
    if (n >= 1000000) return `${(n / 1000000).toFixed(2)}M`;
    if (n >= 1000) return `${(n / 1000).toFixed(1)}K`;
    return String(n || 0);
  };

  const fmtUptime = (ms) => {
    if (!ms || ms <= 0) return "—";
    const m = Math.floor(ms / 60000);
    const h = Math.floor(m / 60);
    return h > 0 ? `${h}h${String(m % 60).padStart(2, "0")}m` : `${m}m`;
  };

  const WINDOW_TABS = [
    { id: "today", label: "Today" },
    { id: "yesterday", label: "Yesterday" },
    { id: "last7d", label: "7 days" },
    { id: "last30d", label: "30 days" },
    { id: "all", label: "All time" },
  ];

  const REASON_LABELS = {
    applied: "Prompt exceeded threshold",
    below_threshold: "Below size threshold",
    not_profitable: "Compression not profitable",
    below_min_chars: "Below minimum chars",
    below_min_tokens: "Below minimum tokens",
    unsupported_model: "Model not in allowlist",
    unsupported_format: "Non-Claude request format",
    timeout: "Compression timed out",
    transform_error: "Transform error",
    passthrough: "Passthrough",
    disabled: "Disabled",
    not_installed: "Not installed",
  };

  let status = $state(null);
  let health = $state(null);
  let stats = $state(null);
  let logs = $state(null);
  let windowId = $state("last7d");
  let loading = $state(true);

  let chartWidth = $state(600);
  let hoveredIdx = $state(-1);

  async function refresh() {
    loading = true;
    try {
      const [statusRes, statsRes, logsRes] = await Promise.all([
        fetch("/api/pxpipe/status", { headers: { "Cache-Control": "no-store" } }),
        fetch("/api/pxpipe/stats"),
        fetch("/api/pxpipe/logs?limit=50"),
      ]);
      status = await statusRes.json();
      stats = await statsRes.json();
      logs = await logsRes.json();
      const healthRes = await fetch("/api/pxpipe/health", { method: "POST" });
      health = await healthRes.json();
    } catch {
      /* sections render placeholders */
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    refresh();
  });

  const w = $derived(stats?.windows?.[windowId]);
  const statusLabel = $derived(
    !status
      ? "—"
      : !status.installed
        ? "Not installed"
        : health?.healthy
          ? "Healthy"
          : status.running
            ? "Running"
            : "Stopped"
  );

  const timeline = $derived(stats?.timeline || []);
  const hasTimelineSavings = $derived(timeline.some((d) => d.tokensSavedEst > 0));

  const H = 220;
  const PAD = { top: 4, right: 8, bottom: 26, left: 48 };
  const plotW = $derived(Math.max(140, chartWidth - PAD.left - PAD.right));
  const plotH = H - PAD.top - PAD.bottom;

  const maxVal = $derived.by(() => {
    const m = Math.max(...timeline.map((d) => Number(d.tokensSavedEst) || 0), 0);
    return m > 0 ? m * 1.1 : 1;
  });
  const yTicks = $derived([0, 0.25, 0.5, 0.75, 1].map((t) => maxVal * t));

  const points = $derived.by(() => {
    if (!timeline.length) return [];
    const n = timeline.length;
    return timeline.map((d, i) => {
      const val = Number(d.tokensSavedEst) || 0;
      const x = n === 1 ? PAD.left + plotW / 2 : PAD.left + (i / (n - 1)) * plotW;
      const y = PAD.top + plotH - (val / maxVal) * plotH;
      return { x, y, val, date: d.date || "" };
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

  const linePath = $derived(smoothLinePath(points));
  const areaPath = $derived.by(() => {
    if (!points.length) return "";
    const baseY = PAD.top + plotH;
    return `${linePath} L ${points[points.length - 1].x} ${baseY} L ${points[0].x} ${baseY} Z`;
  });

  const xTickIndices = $derived.by(() => {
    const n = points.length;
    if (n <= 6) return points.map((_, i) => i);
    const step = Math.ceil((n - 1) / 5);
    const idxs = [];
    for (let i = 0; i < n; i += step) idxs.push(i);
    if (idxs[idxs.length - 1] !== n - 1) idxs.push(n - 1);
    return idxs;
  });

  function handleChartMove(e) {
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

{#snippet summaryCard(label, value, sub, tone)}
  <Card className="p-4">
    <p class="text-xs text-text-muted uppercase tracking-wide">{label}</p>
    <p class={`text-xl font-semibold mt-1 ${tone || ""}`}>{value}</p>
    {#if sub}
      <p class="text-xs text-text-muted mt-0.5">{sub}</p>
    {/if}
  </Card>
{/snippet}

<div class="space-y-6 p-6">
  <div class="flex items-center justify-between flex-wrap gap-3">
    <h2 class="text-lg font-semibold flex items-center gap-2">
      <span class="material-symbols-outlined text-primary">image</span>
      PXPIPE Dashboard
    </h2>
    <div class="flex items-center gap-2">
      <a href="/dashboard/token-saver" class="text-xs text-primary underline hover:opacity-80">
        Token Saver settings
      </a>
      <Button size="sm" variant="ghost" onClick={refresh} disabled={loading}>
        {loading ? "Refreshing…" : "Refresh"}
      </Button>
    </div>
  </div>

  <div class="grid grid-cols-2 md:grid-cols-3 lg:grid-cols-6 gap-3">
    {@render summaryCard(
      "Status",
      statusLabel,
      status?.enabled ? "Enabled in pipeline" : "Disabled in pipeline",
      health?.healthy ? "text-success" : status?.installed ? "text-warning" : "text-text-muted"
    )}
    {@render summaryCard("Version", status?.version ? `v${status.version}` : "—", "pxpipe-proxy", "")}
    {@render summaryCard("Uptime", fmtUptime(status?.uptimeMs), "module loaded", "")}
    {@render summaryCard("Requests", w ? w.requests.toLocaleString() : "—", "", "")}
    {@render summaryCard("Compressed", w ? w.compressed.toLocaleString() : "—", "", "text-success")}
    {@render summaryCard("Bypassed", w ? w.bypassed.toLocaleString() : "—", "", "")}
  </div>

  <Card className="p-4">
    <div class="flex items-center justify-between flex-wrap gap-3 mb-4">
      <h3 class="font-medium">Token savings (estimated)</h3>
      <div class="flex items-center gap-1 rounded-full lg-inset p-1">
        {#each WINDOW_TABS as tab (tab.id)}
          <button
            type="button"
            aria-pressed={windowId === tab.id}
            onclick={() => (windowId = tab.id)}
            class={`px-3 py-1 rounded-full text-xs font-medium transition-colors ${
              windowId === tab.id
                ? "bg-[#e56a4a] text-white shadow-sm"
                : "text-text-muted hover:text-text-main hover:bg-surface-2"
            }`}
          >
            {tab.label}
          </button>
        {/each}
      </div>
    </div>
    <div class="grid grid-cols-2 md:grid-cols-4 gap-4 text-center">
      <div>
        <p class="text-xs text-text-muted">Original tokens</p>
        <p class="text-lg font-semibold">{w ? fmtTokens(w.tokensBeforeEst) : "—"}</p>
      </div>
      <div>
        <p class="text-xs text-text-muted">After PXPIPE</p>
        <p class="text-lg font-semibold">{w ? fmtTokens(w.tokensAfterEst) : "—"}</p>
      </div>
      <div>
        <p class="text-xs text-text-muted">Saved</p>
        <p class="text-lg font-semibold text-success">{w ? fmtTokens(w.tokensSavedEst) : "—"}</p>
      </div>
      <div>
        <p class="text-xs text-text-muted">Reduction</p>
        <p class="text-lg font-semibold text-success">{w ? `${w.savedPct}%` : "—"}</p>
      </div>
    </div>
    <p class="text-xs text-text-muted mt-3">
      Estimates from body size before/after imaging; billed usage per request
      (recorded on the Usage page) remains the ground truth. Images generated:{" "}
      {w ? w.imagesGenerated.toLocaleString() : "—"} · avg compression time:{" "}
      {w ? `${w.avgCompressionMs}ms` : "—"} · errors: {w ? w.errors : "—"}
    </p>
  </Card>

  <Card className="p-4">
    <h3 class="font-medium mb-3">Tokens saved — last 30 days</h3>
    {#if hasTimelineSavings}
      <div class="relative w-full" style="height: 220px;" bind:clientWidth={chartWidth}>
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <svg
          width="100%"
          height={H}
          viewBox={`0 0 ${Math.max(chartWidth, 200)} ${H}`}
          onmousemove={handleChartMove}
          onmouseleave={() => (hoveredIdx = -1)}
          class="overflow-visible"
        >
          <defs>
            <linearGradient id="gradPxpipe" x1="0" y1="0" x2="0" y2="1">
              <stop offset="5%" stop-color="var(--color-success)" stop-opacity="0.25" />
              <stop offset="95%" stop-color="var(--color-success)" stop-opacity="0" />
            </linearGradient>
          </defs>

          {#each yTicks as t, i (i)}
            {@const y = PAD.top + plotH - (t / maxVal) * plotH}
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
              x={PAD.left - 8}
              y={y + 4}
              text-anchor="end"
              font-size="11"
              fill="currentColor"
              fill-opacity="0.6"
            >
              {fmtTokens(Math.round(t))}
            </text>
          {/each}

          {#each xTickIndices as idx (idx)}
            {@const pt = points[idx]}
            {#if pt}
              <text
                x={pt.x}
                y={H - 6}
                text-anchor="middle"
                font-size="11"
                fill="currentColor"
                fill-opacity="0.6"
              >
                {pt.date.slice(5)}
              </text>
            {/if}
          {/each}

          <path d={areaPath} fill="url(#gradPxpipe)" />
          <path d={linePath} fill="none" stroke="var(--color-success)" stroke-width="2" />

          {#if hoveredIdx >= 0 && points[hoveredIdx]}
            {@const hp = points[hoveredIdx]}
            <line
              x1={hp.x}
              x2={hp.x}
              y1={PAD.top}
              y2={PAD.top + plotH}
              stroke="var(--color-border)"
              stroke-dasharray="3 3"
            />
            <circle cx={hp.x} cy={hp.y} r="4" fill="var(--color-success)" stroke="var(--color-surface)" stroke-width="2" />
          {/if}
        </svg>

        {#if hoveredIdx >= 0 && points[hoveredIdx]}
          {@const hp = points[hoveredIdx]}
          <div
            class="pointer-events-none absolute top-2 z-10 px-3 py-2"
            style={`left: ${Math.min(Math.max(hp.x + 12, 8), Math.max(chartWidth - 170, 8))}px; background-color: var(--color-surface); border: 1px solid var(--color-border); border-radius: 12px; box-shadow: var(--lg-shadow); font-size: 12px; color: var(--color-text-main);`}
          >
            <div class="font-medium mb-0.5">{hp.date}</div>
            <div>Tokens saved : {fmtTokens(hp.val)}</div>
          </div>
        {/if}
      </div>
    {:else}
      <div class="h-32 flex items-center justify-center text-text-muted text-sm">
        No savings recorded yet — enable PXPIPE in the Token Saver and route a large Claude-format request.
      </div>
    {/if}
  </Card>

  <Card className="p-4">
    <h3 class="font-medium mb-3">History</h3>
    <div class="overflow-x-auto">
      <table class="w-full text-sm">
        <thead>
          <tr class="text-left text-xs text-text-muted border-b border-border">
            <th class="py-2 pr-3">Time</th>
            <th class="py-2 pr-3">Model</th>
            <th class="py-2 pr-3 text-right">Original</th>
            <th class="py-2 pr-3 text-right">Compressed</th>
            <th class="py-2 pr-3 text-right">Saved</th>
            <th class="py-2 pr-3 text-right">%</th>
            <th class="py-2 pr-3 text-right">Duration</th>
            <th class="py-2">Status</th>
          </tr>
        </thead>
        <tbody>
          {#each (stats?.recent || []).slice(0, 50) as ev, i (`${ev.ts}-${i}`)}
            <tr class="border-b border-border/50">
              <td class="py-1.5 pr-3 whitespace-nowrap text-text-muted">
                {new Date(ev.ts).toLocaleString()}
              </td>
              <td class="py-1.5 pr-3 font-mono text-xs">{ev.provider ? `${ev.provider}/${ev.model}` : ev.model || "—"}</td>
              <td class="py-1.5 pr-3 text-right font-mono text-xs">
                {ev.applied ? fmtTokens(ev.tokensBeforeEst) : "—"}
              </td>
              <td class="py-1.5 pr-3 text-right font-mono text-xs">
                {ev.applied ? fmtTokens(ev.tokensAfterEst) : "—"}
              </td>
              <td class="py-1.5 pr-3 text-right font-mono text-xs text-success">
                {ev.applied ? fmtTokens(ev.tokensSavedEst) : "—"}
              </td>
              <td class="py-1.5 pr-3 text-right font-mono text-xs">
                {ev.applied ? `${ev.savedPct}%` : "—"}
              </td>
              <td class="py-1.5 pr-3 text-right font-mono text-xs">
                {ev.durationMs != null ? `${ev.durationMs}ms` : "—"}
              </td>
              <td class="py-1.5">
                <span
                  class={`text-xs px-2 py-0.5 rounded ${
                    ev.applied
                      ? "bg-success/15 text-success"
                      : ev.reason === "transform_error" || ev.reason === "timeout"
                        ? "bg-danger/15 text-danger"
                        : "bg-warning/15 text-warning"
                  }`}
                  title={ev.detail || ""}
                >
                  {ev.applied ? "Compressed" : REASON_LABELS[ev.reason] || ev.reason}
                </span>
              </td>
            </tr>
          {/each}
          {#if !stats?.recent || stats.recent.length === 0}
            <tr>
              <td colspan="8" class="py-6 text-center text-text-muted text-sm">
                No PXPIPE activity yet
              </td>
            </tr>
          {/if}
        </tbody>
      </table>
    </div>
  </Card>

  <Card className="p-4" id="logs">
    <h3 class="font-medium mb-3">PXPIPE Logs</h3>
    {#if logs?.installLog}
      <pre class="rounded bg-black/5 dark:bg-white/5 p-3 text-xs font-mono overflow-x-auto max-h-64 overflow-y-auto whitespace-pre-wrap">
        {logs.installLog}
      </pre>
    {:else}
      <p class="text-sm text-text-muted">No install log yet.</p>
    {/if}
  </Card>
</div>
