<script>
  import { cn } from "$lib/shared/utils/cn";

  let { children, class: className = undefined, className: classNameProp = undefined, ...rest } = $props();
</script>

<div class={cn("p-4 rounded-[14px] lg-inset", className, classNameProp)} {...rest}>
  {@render children?.()}
</div>
