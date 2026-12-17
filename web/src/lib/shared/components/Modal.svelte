<script>
  import { cn } from "$lib/shared/utils/cn";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";

  let {
    isOpen = false,
    onClose = undefined,
    title = undefined,
    children,
    footer = undefined,
    size = "md",
    closeOnOverlay = true,
    showTrafficLights = true,
    inert = false,
    class: className = undefined,
    className: classNameProp = undefined,
  } = $props();

  let panelEl = $state(null);

  const sizes = {
    sm: "max-w-sm",
    md: "max-w-md",
    lg: "max-w-lg",
    xl: "max-w-xl",
    full: "max-w-4xl",
  };

  useDialogBehavior(() => ({ isOpen, onClose, panel: panelEl }));
</script>

{#if isOpen}
  <div class="fixed inset-0 z-50 flex items-center justify-center p-4">
    <!-- Overlay -->
    <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
    <div
      class="absolute inset-0 lg-scrim fade-in"
      onclick={closeOnOverlay ? onClose : undefined}
    ></div>

    <!-- Modal content -->
    <div
      bind:this={panelEl}
      role="dialog"
      {inert}
      aria-modal="true"
      aria-label={typeof title === "string" ? title : "Dialog"}
      tabindex="-1"
      class={cn(
        "relative w-full lg-glass-strong",
        "rounded-[28px]",
        "lg-materialize",
        sizes[size],
        className,
        classNameProp
      )}
    >
      <!-- Header -->
      {#if title || showTrafficLights}
        <div class="flex min-h-12 items-center justify-between gap-3 border-b border-border p-2 pl-4">
          {#if title}
            <h2 class="min-w-0 truncate text-lg font-semibold text-text-main">
              {#if typeof title === "function"}
                {@render title()}
              {:else}
                {title}
              {/if}
            </h2>
          {:else}
            <span></span>
          {/if}
          <button
            type="button"
            onclick={onClose}
            aria-label="Close"
            class="flex size-8 shrink-0 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/[0.04] hover:text-text-main dark:hover:bg-white/8"
          >
            <span class="material-symbols-outlined text-[18px]">close</span>
          </button>
        </div>
      {/if}

      <!-- Body -->
      <div class="p-6 max-h-[calc(85vh-100px)] overflow-y-auto custom-scrollbar">
        {@render children?.()}
      </div>

      <!-- Footer -->
      {#if footer}
        <div class="flex items-center justify-end gap-3 p-5 px-6 border-t border-border">
          {#if typeof footer === "function"}
            {@render footer()}
          {:else}
            {footer}
          {/if}
        </div>
      {/if}
    </div>
  </div>
{/if}
