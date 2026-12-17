<script>
  import { cn } from "$lib/shared/utils/cn";

  let {
    children,
    title = undefined,
    subtitle = undefined,
    icon = undefined,
    action = undefined,
    padding = "md",
    hover = false,
    elev = false,
    class: className = undefined,
    className: classNameProp = undefined,
    onClick = undefined,
    onclick = undefined,
    ...rest
  } = $props();

  const paddings = {
    none: "",
    xs: "p-3",
    sm: "p-4",
    md: "p-6",
    lg: "p-8",
  };
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class={cn(
    "lg-surface rounded-[18px]",
    elev && "lg-elevated",
    hover && "lg-interactive cursor-pointer",
    paddings[padding],
    className,
    classNameProp
  )}
  onclick={onclick || onClick}
  {...rest}
>
  {#if title || action}
    <div class="flex items-center justify-between mb-4">
      <div class="flex items-center gap-3">
        {#if icon}
          <div class="p-2 rounded-full lg-inset text-text-muted">
            <span class="material-symbols-outlined text-[20px]">{icon}</span>
          </div>
        {/if}
        <div>
          {#if title}
            <h3 class="text-text-main font-semibold">{title}</h3>
          {/if}
          {#if subtitle}
            <p class="text-sm text-text-muted">{subtitle}</p>
          {/if}
        </div>
      </div>
      {#if typeof action === "function"}
        {@render action()}
      {:else if action}
        {action}
      {/if}
    </div>
  {/if}
  {@render children?.()}
</div>
