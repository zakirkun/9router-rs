<script>
  let { until } = $props();

  let remaining = $state("");

  $effect(() => {
    const target = until;
    const updateRemaining = () => {
      const diff = new Date(target).getTime() - Date.now();
      if (diff <= 0) {
        remaining = "";
        return;
      }
      const secs = Math.floor(diff / 1000);
      if (secs < 60) {
        remaining = `${secs}s`;
      } else if (secs < 3600) {
        remaining = `${Math.floor(secs / 60)}m ${secs % 60}s`;
      } else {
        const hrs = Math.floor(secs / 3600);
        const mins = Math.floor((secs % 3600) / 60);
        remaining = `${hrs}h ${mins}m`;
      }
    };

    updateRemaining();
    const interval = setInterval(updateRemaining, 1000);
    return () => clearInterval(interval);
  });
</script>

{#if remaining}
  <span class="text-xs text-orange-500 font-mono">
    ⏱ {remaining}
  </span>
{/if}
