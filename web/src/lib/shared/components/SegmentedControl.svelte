<script>
  import { cn } from "$lib/shared/utils/cn";

  let {
    options = [],
    value = undefined,
    onChange = undefined,
    size = "md",
    ariaLabel = "View",
    class: className = undefined,
    className: classNameProp = undefined,
  } = $props();

  const sizes = {
    sm: "h-7 text-xs",
    md: "h-9 text-sm",
    lg: "h-11 text-base",
  };
</script>

<div
  role="group"
  aria-label={ariaLabel}
  class={cn(
    "inline-flex items-center p-1 rounded-full overflow-x-auto lg-inset",
    className,
    classNameProp
  )}
>
  {#each options as option (option.value)}
    <button
      type="button"
      onclick={() => onChange?.(option.value)}
      aria-pressed={value === option.value}
      class={cn(
        "lg-btn shrink-0 px-4 rounded-full font-medium transition-all duration-300 [transition-timing-function:var(--lg-ease-spring)]",
        sizes[size],
        value === option.value
          ? "lg-segment-active bg-white/90 text-text-main dark:bg-white/12"
          : "text-text-muted hover:text-text-main"
      )}
    >
      {#if option.icon}
        <span class="material-symbols-outlined text-[16px] mr-1.5">
          {option.icon}
        </span>
      {/if}
      {option.label}
    </button>
  {/each}
</div>
