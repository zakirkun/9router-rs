<script>
  import { cn } from "$lib/shared/utils/cn";

  let { class: className = undefined, className: classNameProp = undefined, ...rest } = $props();
</script>

<div
  class={cn("animate-pulse rounded-[10px] bg-black/5 dark:bg-white/10", className, classNameProp)}
  {...rest}
></div>
