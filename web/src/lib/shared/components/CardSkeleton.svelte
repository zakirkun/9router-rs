<script>
  import Skeleton from "./Skeleton.svelte";
</script>

<div class="p-6 rounded-[18px] lg-surface">
  <div class="flex items-center justify-between mb-4">
    <Skeleton className="h-4 w-24" />
    <Skeleton className="size-10 rounded-[10px]" />
  </div>
  <Skeleton className="h-8 w-16 mb-2" />
  <Skeleton className="h-3 w-20" />
</div>
