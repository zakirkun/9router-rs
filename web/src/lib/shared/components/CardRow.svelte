<script>
  import { cn } from "$lib/shared/utils/cn";

  let { children, class: className = undefined, className: classNameProp = undefined, ...rest } = $props();
</script>

<div
  class={cn(
    "p-3 -mx-3 px-3 transition-colors",
    "border-b border-border-subtle last:border-b-0",
    "hover:bg-white/35 dark:hover:bg-white/5 rounded-[10px]",
    className,
    classNameProp
  )}
  {...rest}
>
  {@render children?.()}
</div>
