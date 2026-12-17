<script>
  import Card from "./Card.svelte";
  import Skeleton from "./Skeleton.svelte";

  const TOPOLOGY_SKELETON_NODES = [
    { left: "24%", top: "24%" },
    { left: "76%", top: "24%" },
    { left: "24%", top: "76%" },
    { left: "76%", top: "76%" },
  ];
  const BAR_HEIGHTS = [45, 72, 55, 88, 62, 78, 50, 68];
</script>

<div class="flex min-w-0 flex-col gap-6">
  <!-- OverviewCardsSkeleton -->
  <div class="grid min-w-0 grid-cols-1 gap-3 sm:grid-cols-2 md:grid-cols-3 lg:grid-cols-5 sm:gap-4">
    {#each Array.from({ length: 5 }, (_, i) => i) as i (i)}
      <Card class="flex min-w-0 flex-col items-center gap-2 px-3 py-4 text-center sm:px-4">
        <Skeleton class="h-3 w-24" />
        <Skeleton class="h-6 w-20" />
      </Card>
    {/each}
  </div>

  <!-- Topology + RecentRequests -->
  <div class="grid min-w-0 grid-cols-1 items-stretch gap-2 lg:grid-cols-[minmax(0,2fr)_minmax(280px,1fr)]">
    <div class="relative h-[320px] w-full min-w-0 overflow-hidden rounded-[14px] lg-surface lg-pane-flow sm:h-[480px]">
      <Skeleton class="absolute left-1/2 top-1/2 h-14 w-32 -translate-x-1/2 -translate-y-1/2 rounded-[16px]" />
      {#each TOPOLOGY_SKELETON_NODES as pos, i (i)}
        <Skeleton
          class="absolute h-11 w-24 -translate-x-1/2 -translate-y-1/2 rounded-[14px] sm:w-28"
          style={`left: ${pos.left}; top: ${pos.top};`}
        />
      {/each}
    </div>

    <Card class="flex min-w-0 flex-col overflow-hidden" padding="sm" style="height: 480px;">
      <div class="shrink-0 border-b border-border px-1 py-2">
        <Skeleton class="h-3 w-28" />
      </div>
      <div class="flex flex-1 flex-col gap-3 p-2">
        {#each Array.from({ length: 7 }, (_, i) => i) as i (i)}
          <div class="flex items-center gap-2">
            <Skeleton class="size-2 rounded-full" />
            <Skeleton class="h-3 flex-1" />
            <Skeleton class="h-3 w-14" />
            <Skeleton class="h-3 w-10" />
          </div>
        {/each}
      </div>
    </Card>
  </div>

  <!-- UsageChartSkeleton -->
  <Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
    <Skeleton class="h-9 w-48 rounded-full" />
    <div class="flex w-full items-end gap-2 px-2 pb-3 h-[220px]">
      {#each Array.from({ length: 12 }, (_, i) => i) as i (i)}
        <Skeleton
          class="flex-1 rounded-[6px]"
          style={`height: ${BAR_HEIGHTS[i % BAR_HEIGHTS.length]}%;`}
        />
      {/each}
    </div>
  </Card>

  <!-- BreakdownChartSkeletons -->
  <div class="grid min-w-0 grid-cols-1 gap-2 lg:grid-cols-2">
    {#each [0, 1] as k (k)}
      <Card class="flex min-w-0 flex-col gap-3 p-3 sm:p-4">
        <div class="flex items-center justify-between gap-2">
          <Skeleton class="h-4 w-24" />
          <Skeleton class="h-7 w-24 rounded-full" />
        </div>
        <div class="flex w-full items-end gap-2 px-2 pb-3 h-[180px]">
          {#each Array.from({ length: 7 }, (_, i) => i) as i (i)}
            <Skeleton
              class="flex-1 rounded-[6px]"
              style={`height: ${BAR_HEIGHTS[i % BAR_HEIGHTS.length]}%;`}
            />
          {/each}
        </div>
      </Card>
    {/each}
  </div>

  <!-- UsageTableSkeleton -->
  <Card class="overflow-hidden">
    <div class="border-b border-border-subtle px-4 py-3">
      <Skeleton class="h-4 w-44" />
    </div>
    <div class="px-4 py-3">
      {#each Array.from({ length: 6 }, (_, i) => i) as i (i)}
        <div class="flex items-center gap-3 border-b border-border-subtle py-1.5 last:border-0">
          <Skeleton class="size-6 rounded-full" />
          <Skeleton class="h-3 flex-1" />
          <Skeleton class="h-3 w-20" />
          <Skeleton class="h-3 w-14" />
          <Skeleton class="h-3 w-16" />
        </div>
      {/each}
    </div>
  </Card>
</div>
