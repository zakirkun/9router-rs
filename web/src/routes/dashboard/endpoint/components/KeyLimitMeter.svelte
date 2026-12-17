<script>
  import { KEY_LIMIT_RESETS, KEY_LIMIT_WARN_RATIO } from "$lib/shared/constants/apiKeys.js";
  import { formatLimitAmount } from "$lib/shared/utils/keyLimits.js";

  const fmtDate = (iso) => new Date(iso).toLocaleDateString("en-US", { month: "short", day: "numeric" });
  const fmtFullDate = (iso) => new Date(iso).toLocaleDateString("en-US", { month: "short", day: "numeric", year: "numeric" });

  let { status = null } = $props();

  let limit = $derived(status?.limit);
  let used = $derived(status?.used);
  let ratio = $derived(status?.ratio ?? 0);
  let resetsAt = $derived(status?.resetsAt);
  let expiresAt = $derived(status?.expiresAt);
  let expired = $derived(status?.expired);
  let pct = $derived(limit ? Math.min(100, Math.round(ratio * 100)) : 0);
  let barColor = $derived(
    !limit ? "" : ratio >= 1 ? "bg-red-500" : ratio >= KEY_LIMIT_WARN_RATIO ? "bg-amber-500" : "bg-primary"
  );
  let resetLabel = $derived(
    limit && (resetsAt ? `resets ${fmtDate(resetsAt)}` : KEY_LIMIT_RESETS.find((r) => r.value === limit.reset)?.per)
  );
</script>

{#if status}
  {#if limit}
    <div
      class="flex items-center gap-2 text-xs text-text-muted"
      title={`${formatLimitAmount(limit.type, used)} of ${formatLimitAmount(limit.type, limit.value)} used (${pct}%)`}
    >
      <div
        role="progressbar"
        aria-label="Usage limit"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={pct}
        class="h-1.5 w-20 overflow-hidden rounded-full bg-black/5 dark:bg-white/10"
      >
        <div class={`h-full rounded-full ${barColor}`} style={`width: ${pct}%;`}></div>
      </div>
      <span class="tabular-nums">
        {formatLimitAmount(limit.type, used, { unit: false })} / {formatLimitAmount(limit.type, limit.value)}
      </span>
      <span>· {resetLabel}</span>
    </div>
  {/if}
  {#if expiresAt}
    <span class={`text-xs ${expired ? "text-red-600 dark:text-red-400" : "text-text-muted"}`}>
      {expired ? "Expired" : "Expires"} {fmtFullDate(expiresAt)}
    </span>
  {/if}
{/if}
