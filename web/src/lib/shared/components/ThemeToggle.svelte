<script>
  import { useTheme } from "$lib/shared/hooks/useTheme.svelte.js";
  import { cn } from "$lib/shared/utils/cn";

  let {
    class: className = undefined,
    className: classNameProp = undefined,
    variant = "default",
  } = $props();

  const theme = useTheme();

  const variants = {
    default: cn(
      "flex items-center justify-center size-8 rounded-full",
      "text-text-muted hover:text-text-main",
      "hover:bg-white/45 dark:hover:bg-white/8 transition-colors"
    ),
    card: cn(
      "flex items-center justify-center size-11 rounded-full",
      "lg-glass lg-interactive",
      "text-text-muted hover:text-brand-600",
      "group"
    ),
  };
</script>

<button
  type="button"
  onclick={theme.toggleTheme}
  class={cn(variants[variant], className, classNameProp)}
  aria-label={`Switch to ${theme.isDark ? "light" : "dark"} mode`}
  title={`Switch to ${theme.isDark ? "light" : "dark"} mode`}
>
  <span
    class={cn(
      "material-symbols-outlined",
      variant === "card" && "transition-transform duration-300 group-hover:rotate-12"
    )}
    style="font-size: 18px"
  >
    {theme.isDark ? "light_mode" : "dark_mode"}
  </span>
</button>
