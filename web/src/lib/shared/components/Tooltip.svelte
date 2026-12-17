<script>
  import { onDestroy } from "svelte";

  const SHOW_DELAY_MS = 500;

  let { text = "", children, position = "top", color = undefined } = $props();

  let anchorEl = $state(null);
  let timerId = null;
  let styleStr = $state(null);

  onDestroy(() => {
    window.clearTimeout(timerId);
  });

  function portal(node) {
    document.body.appendChild(node);
    return {
      destroy() {
        node.remove();
      },
    };
  }

  function show() {
    const rect = anchorEl?.getBoundingClientRect();
    if (!rect) return;
    const midX = rect.left + rect.width / 2;
    const midY = rect.top + rect.height / 2;
    let parts = ["position: fixed"];
    if (position === "bottom") {
      parts.push(`top: ${rect.bottom + 6}px`, `left: ${midX}px`, "transform: translateX(-50%)");
    } else if (position === "left") {
      parts.push(`right: ${window.innerWidth - rect.left + 6}px`, `top: ${midY}px`, "transform: translateY(-50%)");
    } else if (position === "right") {
      parts.push(`left: ${rect.right + 6}px`, `top: ${midY}px`, "transform: translateY(-50%)");
    } else {
      parts.push(`bottom: ${window.innerHeight - rect.top + 6}px`, `left: ${midX}px`, "transform: translateX(-50%)");
    }
    if (color) parts.push(`background-color: ${color}`);
    styleStr = parts.join("; ");
  }

  function scheduleShow() {
    window.clearTimeout(timerId);
    timerId = window.setTimeout(show, SHOW_DELAY_MS);
  }

  function hide() {
    window.clearTimeout(timerId);
    styleStr = null;
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={anchorEl}
  class="relative inline-flex"
  onmouseenter={scheduleShow}
  onmouseleave={hide}
  onfocusin={show}
  onfocusout={hide}
>
  {@render children?.()}
  {#if styleStr}
    <div
      use:portal
      role="tooltip"
      class={`pointer-events-none z-50 w-max max-w-56 rounded-[10px] border border-white/15 px-2.5 py-1.5 text-[11px] leading-snug text-white whitespace-normal backdrop-blur-xl shadow-[0_10px_30px_-10px_rgba(0,0,0,0.55)] lg-materialize ${color ? "" : "bg-neutral-900/85"}`}
      style={styleStr}
    >
      {text}
    </div>
  {/if}
</div>
