<script>
  let { until } = $props();
  let remaining = $state("");

  $effect(() => {
    const target = until;
    const update = () => {
      const diff = new Date(target).getTime() - Date.now();
      if (diff <= 0) { remaining = ""; return; }
      const s = Math.floor(diff / 1000);
      if (s < 60) remaining = `${s}s`;
      else if (s < 3600) remaining = `${Math.floor(s / 60)}m ${s % 60}s`;
      else remaining = `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
    };
    update();
    const t = setInterval(update, 1000);
    return () => clearInterval(t);
  });
</script>

{#if remaining}
  <span class="text-xs text-orange-500 font-mono">⏱ {remaining}</span>
{/if}
