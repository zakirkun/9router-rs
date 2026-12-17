<script>
  import { untrack } from "svelte";
  import { formatResetTime, getRemainingPercentage } from "./utils";

  const PAGE_SIZE = 10;

  function formatResetTimeDisplay(resetTime) {
    if (!resetTime) return null;

    try {
      const date = new Date(resetTime);
      const now = new Date();
      const today = new Date(now.getFullYear(), now.getMonth(), now.getDate());
      const tomorrow = new Date(today);
      tomorrow.setDate(tomorrow.getDate() + 1);

      let dayStr = "";
      if (date >= today && date < tomorrow) {
        dayStr = "Today";
      } else if (date >= tomorrow && date < new Date(tomorrow.getTime() + 24 * 60 * 60 * 1000)) {
        dayStr = "Tomorrow";
      } else {
        dayStr = date.toLocaleDateString("en-US", { month: "short", day: "numeric" });
      }

      const timeStr = date.toLocaleTimeString("en-US", {
        hour: "numeric",
        minute: "2-digit",
        hour12: true,
      });

      return `${dayStr}, ${timeStr}`;
    } catch {
      return null;
    }
  }

  function getColorClasses(remainingPercentage) {
    if (remainingPercentage > 70) {
      return {
        text: "text-green-600 dark:text-green-400",
        bg: "bg-green-500",
        bgLight: "bg-green-500/10",
        emoji: "🟢",
      };
    }

    if (remainingPercentage >= 30) {
      return {
        text: "text-yellow-600 dark:text-yellow-400",
        bg: "bg-yellow-500",
        bgLight: "bg-yellow-500/10",
        emoji: "🟡",
      };
    }

    return {
      text: "text-red-600 dark:text-red-400",
      bg: "bg-red-500",
      bgLight: "bg-red-500/10",
      emoji: "🔴",
    };
  }

  function sortQuotas(quotas, sortMode) {
    if (sortMode === "remaining-asc") {
      return [...quotas].sort((a, b) => a.remaining - b.remaining || a.name.localeCompare(b.name));
    }
    if (sortMode === "remaining-desc") {
      return [...quotas].sort((a, b) => b.remaining - a.remaining || a.name.localeCompare(b.name));
    }
    return quotas;
  }

  let {
    quotas = [],
    compact = false,
    sortMode = "default",
    showSortLabel = false,
    onHideQuota = null,
  } = $props();

  let page = $state(1);

  let normalizedQuotas = $derived(
    (quotas || []).map((quota, index) => ({
      ...quota,
      index,
      remaining: getRemainingPercentage(quota),
    }))
  );

  let sortedQuotas = $derived(sortQuotas(normalizedQuotas, sortMode));
  let totalPages = $derived(Math.max(1, Math.ceil(sortedQuotas.length / PAGE_SIZE)));

  $effect(() => {
    void sortMode;
    void quotas;
    untrack(() => {
      page = 1;
    });
  });

  $effect(() => {
    const tp = totalPages;
    untrack(() => {
      if (page > tp) page = tp;
    });
  });

  let currentPageRows = $derived(sortedQuotas.slice((page - 1) * PAGE_SIZE, page * PAGE_SIZE));
  let pageStart = $derived(sortedQuotas.length === 0 ? 0 : (page - 1) * PAGE_SIZE + 1);
  let pageEnd = $derived(Math.min(page * PAGE_SIZE, sortedQuotas.length));

  let cellPad = $derived(compact ? "py-0.5 px-1.5" : "py-2 px-3");
  let nameText = $derived(compact ? "text-[11px]" : "text-sm");
  let resetPrimary = $derived(compact ? "text-[11px]" : "text-sm");
  let resetSecondary = $derived(compact ? "text-[10px] leading-tight" : "text-xs");
  const sortLabel = "Sorted by account remaining";
  let hasHideAction = $derived(typeof onHideQuota === "function");
</script>

{#if quotas && quotas.length > 0}
  <div class="space-y-2">
    {#if showSortLabel}
      <div class="flex justify-end">
        <div class="rounded-md border border-black/10 bg-black/[0.02] px-2 py-1 text-[10px] text-text-muted dark:border-white/10 dark:bg-white/[0.03]">
          {sortLabel}
        </div>
      </div>
    {/if}

    <div class="space-y-px">
      {#each currentPageRows as quota (`${quota.name}-${quota.index}`)}
        {@const isUnlimited = quota.unlimited === true}
        {@const isCreditBalance = quota.isCreditBalance === true}
        {@const colors = isCreditBalance
          ? { text: "text-blue-600 dark:text-blue-400", bg: "bg-blue-500", bgLight: "bg-blue-500/10", emoji: "💰" }
          : getColorClasses(quota.colorPercentage ?? quota.remaining)}
        {@const countdown = quota.neverExpires ? "-" : formatResetTime(quota.resetAt)}
        {@const seeDetails = !quota.neverExpires && !quota.resetAt && Boolean(quota.detailUrl)}
        {@const resetDisplay = quota.emptyMessage
          ? quota.emptyMessage
          : quota.neverExpires
            ? "Never expires"
            : seeDetails
              ? "See details"
              : formatResetTimeDisplay(quota.resetAt)}
        {@const resetSecondaryText = seeDetails && quota.detailUrl ? quota.detailUrl : resetDisplay}
        {@const recurring = quota.recurring !== false}
        {@const countdownLabel = recurring ? `in ${countdown}` : `expires in ${countdown}`}

        <div class={`flex items-center gap-2 hover:bg-black/[0.02] dark:hover:bg-white/[0.02] transition-colors ${cellPad}`}>
          <div class="flex w-36 min-w-0 items-center gap-1.5">
            <span class="text-[10px] shrink-0">{colors.emoji}</span>
            <span class={`${nameText} font-medium text-text-primary truncate`}>{quota.name}</span>
          </div>

          <div class={`min-w-0 flex-1 ${compact ? "space-y-0.5" : "space-y-1.5"}`}>
            {#if !isUnlimited && !isCreditBalance}
              <div
                role="progressbar"
                aria-label={`${quota.name} remaining`}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={Math.max(0, Math.min(100, Math.round(quota.remaining)))}
                class={`${compact ? "h-1" : "h-1.5"} rounded-full overflow-hidden border ${colors.bgLight} ${
                  quota.remaining === 0 ? "border-border" : "border-transparent"
                }`}
              >
                <div
                  class={`h-full transition-all duration-300 ${colors.bg}`}
                  style={`width: ${Math.min(quota.remaining, 100)}%;`}
                ></div>
              </div>
            {/if}

            <div class={`flex items-center justify-between gap-1 min-w-0 ${compact ? "text-[10px]" : "text-xs"}`}>
              <span
                class="text-text-muted tabular-nums truncate"
                title={isUnlimited
                  ? `${quota.used.toLocaleString()} used · Unlimited`
                  : isCreditBalance
                    ? `Credit balance: ${quota.total.toFixed(2)} ${quota.currency || ""}`
                    : `${quota.used.toLocaleString()} / ${quota.total > 0 ? quota.total.toLocaleString() : "∞"}`}
              >
                {isUnlimited
                  ? `${quota.used.toLocaleString()} used · Unlimited`
                  : isCreditBalance
                    ? `Credit: ${quota.total.toFixed(2)} ${quota.currency || ""}`
                    : `${quota.used.toLocaleString()} / ${quota.total > 0 ? quota.total.toLocaleString() : "∞"}${
                        quota.unit ? ` ${quota.unit}` : ""
                      }`}
              </span>
              <span
                class={`font-medium tabular-nums ${
                  isUnlimited
                    ? "text-green-600 dark:text-green-400"
                    : isCreditBalance
                      ? "text-blue-600 dark:text-blue-400"
                      : colors.text
                } shrink-0`}
              >
                {isUnlimited ? "Unlimited" : isCreditBalance ? "" : `${quota.remaining}%`}
              </span>
            </div>
          </div>

          <div class="min-w-0 shrink">
            {#if countdown !== "-" || resetDisplay}
              {#if compact}
                <div class={`${resetPrimary} text-text-primary font-medium truncate`} title={resetSecondaryText || ""}>
                  {#if countdown !== "-"}
                    {countdownLabel}
                  {:else if seeDetails}
                    <a
                      href={quota.detailUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      class={`${resetPrimary} inline-flex items-center gap-0.5 hover:text-text-primary hover:underline`}
                      title={`Open usage details: ${resetSecondaryText}`}
                      aria-label={`Open usage details for ${quota.name}`}
                    >
                      {resetDisplay}
                      <span class="material-symbols-outlined text-[12px]">open_in_new</span>
                    </a>
                  {:else}
                    {resetDisplay}
                  {/if}
                </div>
              {:else}
                <div class="min-w-0 space-y-0.5">
                  {#if countdown !== "-"}
                    <div class={`${resetPrimary} text-text-primary font-medium truncate`}>{countdownLabel}</div>
                  {/if}
                  {#if resetDisplay}
                    <div class={`${resetSecondary} text-text-muted truncate`}>
                      {#if seeDetails}
                        <a
                          href={quota.detailUrl}
                          target="_blank"
                          rel="noopener noreferrer"
                          class={`${resetSecondary} inline-flex items-center gap-0.5 hover:text-text-primary hover:underline`}
                          title={`Open usage details: ${resetSecondaryText}`}
                          aria-label={`Open usage details for ${quota.name}`}
                        >
                          {resetDisplay}
                          <span class="material-symbols-outlined text-[12px]">open_in_new</span>
                        </a>
                      {:else}
                        {resetDisplay}
                      {/if}
                    </div>
                  {/if}
                </div>
              {/if}
            {:else}
              <div class={`${resetPrimary} text-text-muted italic`}>N/A</div>
            {/if}
          </div>

          {#if hasHideAction}
            <button
              type="button"
              onclick={() => onHideQuota(quota)}
              class={`inline-flex shrink-0 items-center justify-center rounded-md text-text-muted transition-colors hover:bg-black/5 hover:text-text-primary dark:hover:bg-white/5 ${compact ? "h-5 w-5" : "h-8 w-8"}`}
              title="Hide this quota row"
              aria-label={`Hide quota ${quota.name}`}
            >
              <span class="material-symbols-outlined text-[15px]">visibility_off</span>
            </button>
          {/if}
        </div>
      {/each}
    </div>

    {#if totalPages > 1}
      <div class="rounded-md border border-black/10 bg-black/[0.02] px-2 py-1.5 dark:border-white/10 dark:bg-white/[0.03]">
        <div class="flex items-center justify-between gap-2 text-[10px] text-text-muted">
          <span>Showing {pageStart}-{pageEnd} of {sortedQuotas.length}</span>
          <span>Page {page} / {totalPages}</span>
        </div>
        <div class="mt-1.5 flex items-center justify-end gap-1">
          <button
            type="button"
            onclick={() => (page = Math.max(1, page - 1))}
            disabled={page === 1}
            class="flex h-8 items-center rounded-md border border-border px-2 text-[10px] text-text-primary tabular-nums transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-white/5"
          >
            Prev
          </button>
          <button
            type="button"
            onclick={() => (page = Math.min(totalPages, page + 1))}
            disabled={page === totalPages}
            class="flex h-8 items-center rounded-md border border-border px-2 text-[10px] text-text-primary tabular-nums transition-colors hover:bg-black/5 disabled:cursor-not-allowed disabled:opacity-40 dark:hover:bg-white/5"
          >
            Next
          </button>
        </div>
      </div>
    {/if}
  </div>
{/if}
