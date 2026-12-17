<script module>
  export const fmt = (n) => new Intl.NumberFormat().format(n || 0);
  export const fmtCost = (n) => `$${(n || 0).toFixed(2)}`;

  export function fmtTime(iso) {
    if (!iso) return "Never";
    const diffMins = Math.floor((Date.now() - new Date(iso)) / 60000);
    if (diffMins < 1) return "Just now";
    if (diffMins < 60) return `${diffMins}m ago`;
    if (diffMins < 1440) return `${Math.floor(diffMins / 60)}h ago`;
    return new Date(iso).toLocaleDateString();
  }
</script>

<script>
  import { untrack } from "svelte";
  import Card from "$lib/shared/components/Card.svelte";
  import { USAGE_VALUE_COLUMNS } from "$lib/shared/utils/usageGrouping";

  const CELL = "px-3 py-2.5";
  const FIXED_COL_WIDTHS = { provider: 12, requests: 9, lastUsed: 10 };
  const VALUE_COL_WIDTH = 10;

  let {
    title = "",
    columns = [],
    groupedData = [],
    tableType = "",
    sortBy = "",
    sortOrder = "asc",
    onToggleSort,
    viewMode = "costs",
    storageKey = "",
    renderDetailCells,
    renderSummaryCells,
    emptyMessage = "",
  } = $props();

  let expanded = $state(new Set());
  let loadedKey = "";

  $effect(() => {
    const key = storageKey;
    untrack(() => {
      loadedKey = key;
      try {
        const saved = localStorage.getItem(key);
        expanded = saved ? new Set(JSON.parse(saved)) : new Set();
      } catch (e) {
        console.error(`Failed to load ${key}:`, e);
        expanded = new Set();
      }
    });
  });

  $effect(() => {
    const key = storageKey;
    const set = expanded;
    if (key !== loadedKey) return;
    try {
      localStorage.setItem(key, JSON.stringify([...set]));
    } catch (e) {
      console.error(`Failed to save ${key}:`, e);
    }
  });

  function toggleGroup(groupKey) {
    const next = new Set(expanded);
    if (next.has(groupKey)) next.delete(groupKey);
    else next.add(groupKey);
    expanded = next;
  }

  let valueColumns = $derived(
    viewMode === "tokens" ? USAGE_VALUE_COLUMNS.tokens : USAGE_VALUE_COLUMNS.costs
  );
  let totalColSpan = $derived(columns.length + valueColumns.length);

  let colWidths = $derived.by(() => {
    const fixedTotal = columns.reduce((sum, col) => sum + (FIXED_COL_WIDTHS[col.field] ?? 0), 0);
    const flexible = columns.filter((col) => FIXED_COL_WIDTHS[col.field] === undefined);
    const share = flexible.length
      ? (100 - fixedTotal - VALUE_COL_WIDTH * valueColumns.length) / flexible.length
      : 0;
    return [
      ...columns.map((col) => FIXED_COL_WIDTHS[col.field] ?? share),
      ...valueColumns.map(() => VALUE_COL_WIDTH),
    ];
  });
</script>

{#snippet sortIcon(field)}
  {#if sortBy !== field}
    <span class="ml-0.5 shrink-0 text-[10px] opacity-25">↕</span>
  {:else}
    <span class="ml-0.5 shrink-0 text-[10px]">{sortOrder === "asc" ? "↑" : "↓"}</span>
  {/if}
{/snippet}

{#snippet valueCells(item, isSummary = false)}
  {#if viewMode === "tokens"}
    <td class={`${CELL} text-right text-text-muted`}>
      {isSummary && item.promptTokens === undefined ? "—" : fmt(item.promptTokens)}
    </td>
    <td class={`${CELL} text-right text-text-muted`}>
      {item.cachedTokens ? fmt(item.cachedTokens) : "—"}
    </td>
    <td class={`${CELL} text-right text-text-muted`}>
      {isSummary && item.completionTokens === undefined ? "—" : fmt(item.completionTokens)}
    </td>
    <td class={`${CELL} text-right font-semibold`}>
      {fmt(item.totalTokens)}
    </td>
  {:else}
    <td class={`${CELL} text-right text-text-muted`}>
      {isSummary && item.inputCost === undefined ? "—" : fmtCost(item.inputCost)}
    </td>
    <td class={`${CELL} text-right text-text-muted`}>
      {item.cachedCost ? fmtCost(item.cachedCost) : "—"}
    </td>
    <td class={`${CELL} text-right text-text-muted`}>
      {isSummary && item.outputCost === undefined ? "—" : fmtCost(item.outputCost)}
    </td>
    <td class={`${CELL} text-right`}>
      <span class="text-[13px] font-semibold text-warning">
        {fmtCost(item.totalCost || item.cost)}
      </span>
    </td>
  {/if}
{/snippet}

<Card class="overflow-hidden">
  {#if title}
    <div class="border-b border-border-subtle bg-surface-2/30 px-4 py-3 backdrop-blur-md">
      <h3 class="font-semibold">{title}</h3>
    </div>
  {/if}
  <div class="overflow-x-auto">
    <table class="w-full table-fixed text-left text-sm tabular-nums [&_td]:truncate [&_th]:overflow-hidden">
      <colgroup>
        {#each colWidths as width, index (index)}
          <col style={`width: ${width}%;`} />
        {/each}
      </colgroup>
      <thead class="bg-[var(--lg-pane-tint)] text-[11px] uppercase tracking-wide text-text-muted backdrop-blur-md">
        <tr>
          {#each columns as col (col.field)}
            <th
              aria-sort={sortBy === col.field ? (sortOrder === "asc" ? "ascending" : "descending") : "none"}
              class={`whitespace-nowrap border-b border-border-subtle px-3 py-2 font-medium ${col.align === "right" ? "text-right" : ""}`}
            >
              <button
                type="button"
                onclick={() => onToggleSort?.(tableType, col.field)}
                class={`inline-flex w-full items-center gap-1 whitespace-nowrap rounded-md px-1 py-0.5 transition-colors hover:bg-black/[0.04] dark:hover:bg-white/[0.06] ${col.align === "right" ? "justify-end" : "justify-start"}`}
              >
                {col.label}
                {@render sortIcon(col.field)}
              </button>
            </th>
          {/each}
          {#each valueColumns as col (col.field)}
            <th
              aria-sort={sortBy === col.field ? (sortOrder === "asc" ? "ascending" : "descending") : "none"}
              class="whitespace-nowrap border-b border-border-subtle px-3 py-2 text-right font-medium"
            >
              <button
                type="button"
                onclick={() => onToggleSort?.(tableType, col.field)}
                class="inline-flex w-full items-center justify-end gap-1 whitespace-nowrap rounded-md px-1 py-0.5 transition-colors hover:bg-black/[0.04] dark:hover:bg-white/[0.06]"
              >
                {col.label}
                {@render sortIcon(col.field)}
              </button>
            </th>
          {/each}
        </tr>
      </thead>
      <tbody class="divide-y divide-border-subtle">
        {#each groupedData as group (group.groupKey)}
          <tr
            class="group-summary cursor-pointer transition-colors hover:bg-white/40 dark:hover:bg-white/[0.04] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40"
            tabindex={0}
            aria-expanded={expanded.has(group.groupKey)}
            onclick={() => toggleGroup(group.groupKey)}
            onkeydown={(event) => {
              if (event.key === "Enter" || event.key === " ") {
                event.preventDefault();
                toggleGroup(group.groupKey);
              }
            }}
          >
            <td class="px-3 py-2.5">
              <div class="flex items-center gap-2">
                <span class={`flex h-6 w-6 shrink-0 items-center justify-center rounded-full lg-inset transition-transform ${expanded.has(group.groupKey) ? "rotate-90" : ""}`}>
                  <span class="material-symbols-outlined text-[15px] leading-none text-text-muted">
                    chevron_right
                  </span>
                </span>
                <span
                  title={group.groupKey}
                  class={`min-w-0 truncate font-medium transition-colors ${group.summary.pending > 0 ? "text-primary" : ""}`}
                >
                  {group.groupKey}
                </span>
              </div>
            </td>
            {@render renderSummaryCells(group)}
            {@render valueCells(group.summary, true)}
          </tr>
          {#if expanded.has(group.groupKey)}
            {#each group.items as item (`detail-${item.key}`)}
              <tr class="group-detail transition-colors hover:bg-white/25 dark:hover:bg-white/[0.03] [&>td:first-child]:pl-11">
                {@render renderDetailCells(item)}
                {@render valueCells(item, false)}
              </tr>
            {/each}
          {/if}
        {/each}
        {#if groupedData.length === 0}
          <tr>
            <td colspan={totalColSpan} class="px-3 py-8 text-center text-text-muted">
              {emptyMessage}
            </td>
          </tr>
        {/if}
      </tbody>
    </table>
  </div>
</Card>
