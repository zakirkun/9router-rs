<script>
  import { cn } from "$lib/shared/utils/cn";

  let { children, actions = undefined, class: className = undefined, className: classNameProp = undefined, ...rest } = $props();
</script>

<div
  class={cn(
    "group flex items-center justify-between p-3 -mx-3 px-3",
    "border-b border-border-subtle last:border-b-0",
    "hover:bg-white/35 dark:hover:bg-white/5 transition-colors rounded-[10px]",
    className,
    classNameProp
  )}
  {...rest}
>
  <div class="flex-1 min-w-0">{@render children?.()}</div>
  {#if actions}
    <div class="flex items-center gap-1 opacity-100 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 transition-opacity">
      {#if typeof actions === "function"}
        {@render actions()}
      {:else}
        {actions}
      {/if}
    </div>
  {/if}
</div>
