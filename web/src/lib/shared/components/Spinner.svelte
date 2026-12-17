<script>
  import { cn } from "$lib/shared/utils/cn";

  let { size = "md", class: className = undefined, className: classNameProp = undefined } = $props();

  const sizes = {
    sm: "size-4",
    md: "size-6",
    lg: "size-8",
    xl: "size-12",
  };
</script>

<span
  class={cn(
    "material-symbols-outlined animate-spin text-brand-600",
    sizes[size],
    className,
    classNameProp
  )}
>
  progress_activity
</span>
