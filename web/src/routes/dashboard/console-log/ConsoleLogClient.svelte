<script>
  import { Card, Button } from "$lib/shared/components";
  import { CONSOLE_LOG_CONFIG } from "$lib/shared/constants/config";

  const LOG_LEVEL_COLORS = {
    LOG: "text-green-600 dark:text-green-400",
    INFO: "text-blue-700 dark:text-blue-400",
    WARN: "text-amber-700 dark:text-amber-400",
    ERROR: "text-red-700 dark:text-red-400",
    DEBUG: "text-purple-700 dark:text-purple-400",
  };

  function getLineColor(line) {
    const match = line.match(/\[(\w+)\]/g);
    const levelTag = match ? match[1]?.replace(/\[|\]/g, "") : null;
    return LOG_LEVEL_COLORS[levelTag] || "text-green-600 dark:text-green-400";
  }

  let logs = $state([]);
  let connected = $state(false);
  let logEl = $state(null);

  async function handleClear() {
    try {
      await fetch("/api/translator/console-logs", { method: "DELETE" });
    } catch (err) {
      console.error("Failed to clear console logs:", err);
    }
  }

  $effect(() => {
    const es = new EventSource("/api/translator/console-logs/stream");

    es.onopen = () => (connected = true);

    es.onmessage = (e) => {
      const msg = JSON.parse(e.data);
      if (msg.type === "init") {
        logs = msg.logs.slice(-CONSOLE_LOG_CONFIG.maxLines);
      } else if (msg.type === "line") {
        const next = [...logs, msg.line];
        logs = next.length > CONSOLE_LOG_CONFIG.maxLines ? next.slice(-CONSOLE_LOG_CONFIG.maxLines) : next;
      } else if (msg.type === "lines") {
        const next = [...logs, ...msg.lines];
        logs = next.length > CONSOLE_LOG_CONFIG.maxLines ? next.slice(-CONSOLE_LOG_CONFIG.maxLines) : next;
      } else if (msg.type === "clear") {
        logs = [];
      }
    };

    es.onerror = () => (connected = false);

    return () => es.close();
  });

  $effect(() => {
    void logs;
    if (!logEl) return;
    logEl.scrollTop = logEl.scrollHeight;
  });
</script>

<div class="">
  <Card>
    <div class="flex items-center justify-end px-4 pt-3 pb-2">
      <Button size="sm" variant="outline" icon="delete" onClick={handleClear}>
        Clear
      </Button>
    </div>
    <div
      bind:this={logEl}
      role="log"
      aria-live="polite"
      class="bg-surface-2 rounded-b-[14px] p-4 text-xs font-mono h-[calc(100dvh-14rem)] min-h-[280px] overflow-y-auto"
    >
      {#if logs.length === 0}
        <span class="text-text-muted">No console logs yet.</span>
      {:else}
        <div class="space-y-0.5">
          {#each logs as line, i (i)}
            <div><span class={getLineColor(line)}>{line}</span></div>
          {/each}
        </div>
      {/if}
    </div>
  </Card>
</div>
