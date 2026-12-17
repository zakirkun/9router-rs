<script>
  import { cn } from "$lib/shared/utils/cn";
  import { formatResetTime } from "./utils";

  const getColorClasses = (remainingPercentage) => {
    if (remainingPercentage > 70) {
      return {
        text: "text-green-500",
        bg: "bg-green-500",
        bgLight: "bg-green-500/10",
        emoji: "🟢",
      };
    }

    if (remainingPercentage >= 30) {
      return {
        text: "text-yellow-500",
        bg: "bg-yellow-500",
        bgLight: "bg-yellow-500/10",
        emoji: "🟡",
      };
    }

    return {
      text: "text-red-500",
      bg: "bg-red-500",
      bgLight: "bg-red-500/10",
      emoji: "🔴",
    };
  };

  const formatResetTimeDisplay = (resetTime) => {
    if (!resetTime) return null;

    try {
      const resetDate = new Date(resetTime);
      const now = new Date();
      const isToday = resetDate.toDateString() === now.toDateString();
      const isTomorrow = resetDate.toDateString() === new Date(now.getTime() + 86400000).toDateString();

      const timeStr = resetDate.toLocaleTimeString(undefined, {
        hour: "2-digit",
        minute: "2-digit",
        hour12: true,
      });

      if (isToday) return `Today, ${timeStr}`;
      if (isTomorrow) return `Tomorrow, ${timeStr}`;

      return resetDate.toLocaleString(undefined, {
        month: "short",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
        hour12: true,
      });
    } catch {
      return null;
    }
  };

  let {
    percentage = 0,
    label = "",
    used = 0,
    total = 0,
    unlimited = false,
    resetTime = null,
    recurring = true,
  } = $props();

  let colors = $derived(getColorClasses(percentage));
  let countdown = $derived(formatResetTime(resetTime));
  let resetDisplay = $derived(formatResetTimeDisplay(resetTime));
  let resetWord = $derived(recurring ? "Reset" : "Expires");
  let remaining = $derived(percentage);
</script>

<div class="space-y-2">
  <div class="flex items-center justify-between text-sm">
    <span class="font-semibold text-text-primary">{label}</span>
    <div class="flex items-center gap-1.5">
      <span class="text-xs">{colors.emoji}</span>
      <span class={cn("font-medium", colors.text)}>{remaining}%</span>
    </div>
  </div>

  {#if !unlimited}
    <div class={cn("h-2 rounded-full overflow-hidden", colors.bgLight)}>
      <div
        class={cn("h-full transition-all duration-300", colors.bg)}
        style={`width: ${Math.min(remaining, 100)}%;`}
      ></div>
    </div>
  {/if}

  <div class="flex items-center justify-between text-xs text-text-muted">
    <span>{used.toLocaleString()} / {total.toLocaleString()} requests</span>
    {#if countdown !== "-"}
      <div class="flex items-center gap-1">
        <span>•</span>
        <span class="font-medium">{resetWord} in {countdown}</span>
      </div>
    {/if}
  </div>

  {#if resetDisplay}
    <div class="text-xs text-text-muted/70">
      {resetWord} at {resetDisplay}
    </div>
  {/if}
</div>
