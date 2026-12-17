<script>
  let { status = null } = $props();
</script>

{#if status?.expired || status?.blocked}
  <span class="rounded-full bg-red-500/10 px-2 py-0.5 text-[10px] font-medium text-red-600 dark:text-red-400">
    {status.expired ? "Expired" : "Limit reached"}
  </span>
{/if}
