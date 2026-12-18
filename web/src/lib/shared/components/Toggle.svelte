<script>
  import { cn } from "$lib/shared/utils/cn";

  let {
    checked = false,
    onChange = undefined,
    label = undefined,
    description = undefined,
    title = undefined,
    disabled = false,
    size = "md",
    class: className = undefined,
    className: classNameProp = undefined,
    "aria-label": ariaLabel = undefined,
    ...restProps
  } = $props();

  const sizes = {
    sm: { track: "w-8 h-4", thumb: "size-3", translate: "translate-x-4" },
    md: { track: "w-11 h-6", thumb: "size-5", translate: "translate-x-5" },
    lg: { track: "w-14 h-7", thumb: "size-6", translate: "translate-x-7" },
  };

  function handleClick() {
    if (!disabled && onChange) onChange(!checked);
  }
</script>

<div
  class={cn(
    "flex items-center gap-3",
    disabled && "opacity-50 cursor-not-allowed",
    className,
    classNameProp
  )}
>
  <button
    {...restProps}
    type="button"
    role="switch"
    aria-checked={checked}
    aria-label={ariaLabel || label || title || description || "Toggle"}
    {title}
    {disabled}
    onclick={handleClick}
    class={cn(
      "relative inline-flex shrink-0 cursor-pointer rounded-full",
      "before:absolute before:-inset-2.5 before:content-['']",
      "transition-all duration-300 [transition-timing-function:var(--lg-ease-spring)]",
      "focus:outline-none focus:ring-2 focus:ring-brand-500/30",
      checked ? "bg-brand-600" : "lg-inset",
      sizes[size].track,
      disabled && "cursor-not-allowed"
    )}
  >
    <span
      class={cn(
        "pointer-events-none inline-block rounded-full bg-white shadow-[0_1px_2px_rgba(0,0,0,0.20)]",
        "transform transition duration-300 [transition-timing-function:var(--lg-ease-spring)]",
        checked ? sizes[size].translate : "translate-x-0.5",
        sizes[size].thumb,
        "mt-0.5"
      )}
    ></span>
  </button>
  {#if label || description}
    <div class="flex flex-col">
      {#if label}
        <span class="text-sm font-medium text-text-main">{label}</span>
      {/if}
      {#if description}
        <span class="text-xs text-text-muted">{description}</span>
      {/if}
    </div>
  {/if}
</div>
