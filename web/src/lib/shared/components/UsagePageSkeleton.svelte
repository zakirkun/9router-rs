<script>
  import Skeleton from "./Skeleton.svelte";
  import UsageStatsSkeleton from "./UsageStatsSkeleton.svelte";
</script>

<div class="flex min-w-0 flex-col gap-6 px-1 sm:px-0">
  <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
    <Skeleton class="h-9 w-40 rounded-full" />
    <Skeleton class="h-9 w-56 rounded-full" />
  </div>
  <UsageStatsSkeleton />
</div>
