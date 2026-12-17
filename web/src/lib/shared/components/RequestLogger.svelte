<script>
  import Card from "./Card.svelte";
  import Toggle from "./Toggle.svelte";

  let logs = $state([]);
  let loading = $state(true);
  let autoRefresh = $state(true);

  async function fetchLogs(showLoading = true) {
    if (showLoading) loading = true;
    try {
      const res = await fetch("/api/usage/request-logs");
      if (res.ok) {
        const data = await res.json();
        logs = data;
      }
    } catch (error) {
      console.error("Failed to fetch logs:", error);
    } finally {
      if (showLoading) loading = false;
    }
  }

  $effect(() => {
    fetchLogs();
  });

  $effect(() => {
    if (!autoRefresh) return;
    const interval = setInterval(() => {
      fetchLogs(false);
    }, 3000);
    return () => clearInterval(interval);
  });
</script>

<div class="flex flex-col gap-4">
  <div class="flex items-center justify-between">
    <h2 class="text-xl font-semibold">Request Logs</h2>
    <div class="flex items-center gap-2">
      <Toggle
        size="sm"
        checked={autoRefresh}
        onChange={(v) => (autoRefresh = v)}
        label="Auto Refresh (3s)"
      />
    </div>
  </div>

  <Card class="overflow-hidden bg-surface-2">
    <div class="p-0 overflow-x-auto max-h-[600px] overflow-y-auto font-mono text-xs">
      {#if loading && logs.length === 0}
        <div class="p-8 text-center text-text-muted">Loading logs...</div>
      {:else if logs.length === 0}
        <div class="p-8 text-center text-text-muted">No logs recorded yet.</div>
      {:else}
        <table class="w-full text-left border-collapse whitespace-nowrap">
          <thead class="sticky top-0 bg-surface-2 border-b border-border z-10">
            <tr>
              <th class="px-3 py-2 border-r border-border">DateTime</th>
              <th class="px-3 py-2 border-r border-border">Model</th>
              <th class="px-3 py-2 border-r border-border">Provider</th>
              <th class="px-3 py-2 border-r border-border">Account</th>
              <th class="px-3 py-2 border-r border-border">In</th>
              <th class="px-3 py-2 border-r border-border">Out</th>
              <th class="px-3 py-2">Status</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-border/50">
            {#each logs as log, i (i)}
              {@const parts = log.split(" | ")}
              {#if parts.length >= 7}
                {@const status = parts[6]}
                {@const isPending = status.includes("PENDING")}
                {@const isFailed = status.includes("FAILED")}
                {@const isSuccess = status.includes("OK")}
                <tr class={`hover:bg-primary/5 transition-colors ${isPending ? "bg-primary/5" : ""}`}>
                  <td class="px-3 py-1.5 border-r border-border text-text-muted">{parts[0]}</td>
                  <td class="px-3 py-1.5 border-r border-border font-medium">{parts[1]}</td>
                  <td class="px-3 py-1.5 border-r border-border">
                    <span class="px-1.5 py-0.5 rounded bg-surface-2 border border-border text-[10px] uppercase font-bold">
                      {parts[2]}
                    </span>
                  </td>
                  <td class="px-3 py-1.5 border-r border-border truncate max-w-[150px]" title={parts[3]}>{parts[3]}</td>
                  <td class="px-3 py-1.5 border-r border-border text-right text-primary">{parts[4]}</td>
                  <td class="px-3 py-1.5 border-r border-border text-right text-success">{parts[5]}</td>
                  <td class={`px-3 py-1.5 font-bold ${isSuccess ? "text-success" : isFailed ? "text-error" : "text-primary animate-pulse"}`}>
                    {status}
                  </td>
                </tr>
              {/if}
            {/each}
          </tbody>
        </table>
      {/if}
    </div>
  </Card>
  <div class="text-[10px] text-text-muted italic">
    Logs are loaded from the request history database.
  </div>
</div>
