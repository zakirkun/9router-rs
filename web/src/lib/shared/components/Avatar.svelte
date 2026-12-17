<script>
  import { cn } from "$lib/shared/utils/cn";

  let {
    src = undefined,
    alt = "Avatar",
    name = undefined,
    size = "md",
    class: className = undefined,
    className: classNameProp = undefined,
  } = $props();

  const sizes = {
    xs: "size-6 text-xs",
    sm: "size-8 text-sm",
    md: "size-10 text-base",
    lg: "size-12 text-lg",
    xl: "size-16 text-xl",
  };

  const getInitials = (n) => {
    if (!n) return "?";
    const parts = n.split(" ");
    if (parts.length >= 2) {
      return `${parts[0][0]}${parts[1][0]}`.toUpperCase();
    }
    return n.substring(0, 2).toUpperCase();
  };

  const getColorFromName = (n) => {
    if (!n) return "bg-brand-600";
    const colors = [
      "bg-red-500",
      "bg-orange-500",
      "bg-amber-500",
      "bg-yellow-500",
      "bg-lime-500",
      "bg-green-500",
      "bg-emerald-500",
      "bg-teal-500",
      "bg-cyan-500",
      "bg-sky-500",
      "bg-blue-500",
      "bg-indigo-500",
      "bg-violet-500",
      "bg-purple-500",
      "bg-fuchsia-500",
      "bg-pink-500",
      "bg-rose-500",
    ];
    const index = n.charCodeAt(0) % colors.length;
    return colors[index];
  };
</script>

{#if src}
  <div
    class={cn(
      "rounded-full bg-cover bg-center bg-no-repeat",
      "ring-2 ring-white dark:ring-surface-dark shadow-sm",
      sizes[size],
      className,
      classNameProp
    )}
    style={`background-image: url(${src})`}
    role="img"
    aria-label={alt}
  ></div>
{:else}
  <div
    class={cn(
      "rounded-full flex items-center justify-center font-semibold text-white",
      "ring-2 ring-white dark:ring-surface-dark shadow-sm",
      sizes[size],
      getColorFromName(name),
      className,
      classNameProp
    )}
    role="img"
    aria-label={alt}
  >
    {getInitials(name)}
  </div>
{/if}
