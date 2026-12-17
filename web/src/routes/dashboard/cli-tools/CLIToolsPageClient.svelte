<script>
  import { onMount } from "svelte";
  import { CardSkeleton } from "$lib/shared/components";
  import { CLI_TOOLS, MITM_TOOLS } from "$lib/shared/constants/cliTools";
  import { MitmLinkCard } from "./components";
  import ToolSummaryCard from "./components/ToolSummaryCard.svelte";

  const ALL_STATUSES_URL = "/api/cli-tools/all-statuses";

  let { machineId = "" } = $props();

  let loading = $state(true);
  let toolStatuses = $state({});

  onMount(() => {
    let mounted = true;
    (async () => {
      try {
        const res = await fetch(ALL_STATUSES_URL);
        if (res.ok && mounted) toolStatuses = await res.json();
      } catch (error) {
        console.log("Error fetching tool statuses:", error);
      } finally {
        if (mounted) loading = false;
      }
    })();
    return () => {
      mounted = false;
    };
  });

  const regularTools = Object.entries(CLI_TOOLS);
  const mitmTools = Object.entries(MITM_TOOLS);
</script>

{#if loading}
  <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3 sm:gap-4">
    <CardSkeleton />
    <CardSkeleton />
    <CardSkeleton />
    <CardSkeleton />
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else}
  <div class="mx-auto flex w-full max-w-5xl flex-col gap-6 px-1 sm:px-0">
    <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3 sm:gap-4">
      {#each regularTools as [toolId, tool] (toolId)}
        <ToolSummaryCard {toolId} {tool} status={toolStatuses[toolId]} />
      {/each}
    </div>
    <div class="flex flex-col gap-3 sm:gap-4">
      <div class="flex items-center gap-2 px-1">
        <span class="material-symbols-outlined text-[18px] text-primary">security</span>
        <h2 class="text-sm font-semibold text-text-main">MITM Tools</h2>
      </div>
      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3 sm:gap-4">
        {#each mitmTools as [toolId, tool] (toolId)}
          <MitmLinkCard {tool} />
        {/each}
      </div>
    </div>
  </div>
{/if}
