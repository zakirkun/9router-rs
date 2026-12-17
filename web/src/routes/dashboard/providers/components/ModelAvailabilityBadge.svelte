<script>
  /**
   * ModelAvailabilityBadge — compact inline status indicator
   *
   * Shows green when all models are operational, or amber/red when there are
   * issues, with a hover popover for details and cooldown clearing.
   */

  import { onMount } from "svelte";
  import { Button } from "$lib/shared/components";
  import { useNotificationStore } from "$lib/store/notificationStore";

  const STATUS_CONFIG = {
    available: { icon: "check_circle", color: "var(--color-success)", label: "Available" },
    cooldown: { icon: "schedule", color: "var(--color-warning)", label: "Cooldown" },
    unavailable: { icon: "error", color: "var(--color-danger)", label: "Unavailable" },
    unknown: { icon: "help", color: "var(--color-text-muted)", label: "Unknown" },
  };

  let data = $state(null);
  let loading = $state(true);
  let expanded = $state(false);
  let clearing = $state(null);
  let ref = $state(null);
  let triggerRef = $state(null);
  const notify = useNotificationStore.getState();

  const fetchStatus = async () => {
    try {
      const res = await fetch("/api/models/availability");
      if (res.ok) {
        const json = await res.json();
        data = json;
      }
    } catch {
      // silent fail — will retry
    } finally {
      loading = false;
    }
  };

  onMount(() => {
    fetchStatus();
    const interval = setInterval(fetchStatus, 30000);
    return () => clearInterval(interval);
  });

  // Close popover on outside click
  $effect(() => {
    const isExpanded = expanded;
    const handleClick = (e) => {
      if (ref && !ref.contains(e.target)) expanded = false;
    };
    const handleKey = (e) => {
      if (e.key !== "Escape") return;
      expanded = false;
      triggerRef?.focus();
    };
    if (isExpanded) {
      document.addEventListener("mousedown", handleClick);
      document.addEventListener("keydown", handleKey);
    }
    return () => {
      document.removeEventListener("mousedown", handleClick);
      document.removeEventListener("keydown", handleKey);
    };
  });

  const handleClearCooldown = async (provider, model) => {
    clearing = `${provider}:${model}`;
    try {
      const res = await fetch("/api/models/availability", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action: "clearCooldown", provider, model }),
      });
      if (res.ok) {
        notify.success(`Cooldown cleared for ${model}`);
        await fetchStatus();
      } else {
        notify.error("Failed to clear cooldown");
      }
    } catch {
      notify.error("Failed to clear cooldown");
    } finally {
      clearing = null;
    }
  };

  const models = $derived(data?.models || []);
  const unavailableCount = $derived(
    data?.unavailableCount || models.filter((m) => m.status !== "available").length
  );
  const isHealthy = $derived(unavailableCount === 0);

  // Group unhealthy models by provider
  const byProvider = $derived.by(() => {
    const grouped = {};
    models.forEach((m) => {
      if (m.status === "available") return;
      const key = m.provider || "unknown";
      if (!grouped[key]) grouped[key] = [];
      grouped[key].push(m);
    });
    return grouped;
  });
</script>

{#if !loading}
  <div class="relative" bind:this={ref}>
    <button
      bind:this={triggerRef}
      type="button"
      onclick={() => (expanded = !expanded)}
      aria-expanded={expanded}
      aria-haspopup="dialog"
      aria-controls="model-status-popover"
      class={`inline-flex items-center gap-1.5 px-3 py-1.5 rounded-full text-xs font-medium border transition-colors ${
        isHealthy
          ? "bg-emerald-500/10 border-emerald-500/20 text-emerald-700 dark:text-emerald-400 hover:bg-emerald-500/15"
          : "bg-amber-500/10 border-amber-500/20 text-amber-700 dark:text-amber-400 hover:bg-amber-500/15"
      }`}
    >
      <span aria-hidden="true" class="material-symbols-outlined text-[14px]">
        {isHealthy ? "verified" : "warning"}
      </span>
      {isHealthy
        ? "All models operational"
        : `${unavailableCount} model${unavailableCount !== 1 ? "s" : ""} with issues`}
    </button>

    {#if expanded}
      <div
        id="model-status-popover"
        role="dialog"
        aria-label="Model status"
        class="absolute top-full right-0 mt-2 w-80 lg-menu rounded-[16px] lg-materialize z-50 overflow-hidden"
      >
        <div class="flex items-center justify-between px-4 py-3 border-b border-border bg-bg">
          <div class="flex items-center gap-2">
            <span
              class="material-symbols-outlined text-[16px]"
              style:color={isHealthy ? "var(--color-success)" : "var(--color-warning)"}
            >
              {isHealthy ? "verified" : "warning"}
            </span>
            <span class="text-sm font-semibold text-text-main">Model Status</span>
          </div>
          <button
            type="button"
            onclick={fetchStatus}
            aria-label="Refresh model status"
            class="p-1.5 rounded-lg hover:bg-surface text-text-muted hover:text-text-main transition-colors"
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[14px]">refresh</span>
          </button>
        </div>

        <div class="px-4 py-3 max-h-60 overflow-y-auto">
          {#if isHealthy}
            <p class="text-sm text-text-muted text-center py-2">
              All models are responding normally.
            </p>
          {:else}
            <div class="flex flex-col gap-2.5">
              {#each Object.entries(byProvider) as [provider, provModels] (provider)}
                <div>
                  <p class="text-xs font-semibold text-text-main mb-1.5 capitalize">{provider}</p>
                  <div class="flex flex-col gap-1">
                    {#each provModels as m (`${m.provider}-${m.model}`)}
                      {@const status = STATUS_CONFIG[m.status] || STATUS_CONFIG.unknown}
                      {@const isClearing = clearing === `${m.provider}:${m.model}`}
                      <div
                        class="flex items-center justify-between px-2.5 py-1.5 rounded-lg bg-surface/30"
                      >
                        <div class="flex items-center gap-1.5 min-w-0">
                          <span
                            class="material-symbols-outlined text-[14px] shrink-0"
                            style:color={status.color}
                          >
                            {status.icon}
                          </span>
                          <span class="font-mono text-xs text-text-main truncate">{m.model}</span>
                        </div>
                        {#if m.status === "cooldown"}
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() => handleClearCooldown(m.provider, m.model)}
                            disabled={isClearing}
                            class="text-[10px] px-1.5! py-0.5! ml-2"
                          >
                            {isClearing ? "..." : "Clear"}
                          </Button>
                        {/if}
                      </div>
                    {/each}
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      </div>
    {/if}
  </div>
{/if}
