<script>
  import Card from "$lib/shared/components/Card.svelte";

  const fmt = (n) => new Intl.NumberFormat().format(n || 0);
  const fmtCost = (n) => `$${(n || 0).toFixed(2)}`;

  let { stats } = $props();
</script>

<div class="grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2 md:grid-cols-3 lg:grid-cols-5 sm:gap-4">
  <Card class="flex min-w-0 flex-col items-center text-center gap-1 px-3 py-3 sm:px-4">
    <span class="text-text-muted text-xs uppercase font-semibold sm:text-sm">Total Requests</span>
    <span class="w-full truncate text-lg font-bold text-text-main tabular-nums xl:text-xl" title={fmt(stats.totalRequests)}>{fmt(stats.totalRequests)}</span>
  </Card>
  <Card class="flex min-w-0 flex-col items-center text-center gap-1 px-3 py-3 sm:px-4">
    <span class="text-text-muted text-xs uppercase font-semibold sm:text-sm">Total Input Tokens</span>
    <span class="w-full truncate text-lg font-bold text-primary tabular-nums xl:text-xl" title={fmt(stats.totalPromptTokens)}>{fmt(stats.totalPromptTokens)}</span>
  </Card>
  <Card class="flex min-w-0 flex-col items-center text-center gap-1 px-3 py-3 sm:px-4">
    <span class="text-text-muted text-xs uppercase font-semibold sm:text-sm">Cached Tokens</span>
    <span class="w-full truncate text-lg font-bold text-info tabular-nums xl:text-xl" title={fmt(stats.totalCachedTokens)}>{fmt(stats.totalCachedTokens)}</span>
  </Card>
  <Card class="flex min-w-0 flex-col items-center text-center gap-1 px-3 py-3 sm:px-4">
    <span class="text-text-muted text-xs uppercase font-semibold sm:text-sm">Output Tokens</span>
    <span class="w-full truncate text-lg font-bold text-success tabular-nums xl:text-xl" title={fmt(stats.totalCompletionTokens)}>{fmt(stats.totalCompletionTokens)}</span>
  </Card>
  <Card class="flex min-w-0 flex-col items-center text-center gap-1 px-3 py-3 sm:px-4">
    <span class="text-text-muted text-xs uppercase font-semibold sm:text-sm">Est. Cost</span>
    <span class="w-full truncate text-lg font-bold text-warning tabular-nums xl:text-xl" title={`~${fmtCost(stats.totalCost)}`}>~{fmtCost(stats.totalCost)}</span>
    <span class="text-[10px] text-text-muted">Estimated, not actual billing</span>
  </Card>
</div>
