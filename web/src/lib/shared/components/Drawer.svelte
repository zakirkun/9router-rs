<script>
  import { cn } from "$lib/shared/utils/cn";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";

  let {
    isOpen = false,
    onClose = undefined,
    title = undefined,
    children,
    width = "md",
    class: className = undefined,
    className: classNameProp = undefined,
  } = $props();

  let panelEl = $state(null);

  const widths = {
    sm: "w-[400px]",
    md: "w-[500px]",
    lg: "w-[600px]",
    xl: "w-[800px]",
    full: "w-full",
  };

  useDialogBehavior(() => ({ isOpen, onClose, panel: panelEl }));
</script>

{#if isOpen}
  <div class="fixed inset-0 z-50">
    <!-- Overlay -->
    <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
    <div
      class="absolute inset-0 lg-scrim fade-in cursor-pointer"
      onclick={onClose}
      aria-hidden="true"
    ></div>

    <!-- Drawer panel -->
    <div
      bind:this={panelEl}
      role="dialog"
      aria-modal="true"
      aria-label={title || "Panel"}
      tabindex="-1"
      class={cn(
        "absolute right-0 top-0 h-full lg-glass-strong flex flex-col",
        "max-w-full slide-in-right",
        "border-l border-border",
        "rounded-l-[28px] overflow-hidden",
        widths[width] || widths.md,
        className,
        classNameProp
      )}
    >
      <!-- Header -->
      <div class="flex items-center justify-between p-6 border-b border-border flex-shrink-0">
        <div class="flex items-center gap-3">
          {#if title}
            <h2 class="text-lg font-semibold text-text-main">{title}</h2>
          {/if}
        </div>
        <button
          type="button"
          onclick={onClose}
          aria-label="Close panel"
          class="p-2.5 rounded-full text-text-muted hover:bg-white/45 dark:hover:bg-white/8 hover:text-text-main transition-colors"
        >
          <span class="material-symbols-outlined text-[20px]">close</span>
        </button>
      </div>

      <!-- Body -->
      <div class="flex-1 overflow-y-auto p-6 custom-scrollbar">
        {@render children?.()}
      </div>
    </div>
  </div>
{/if}
