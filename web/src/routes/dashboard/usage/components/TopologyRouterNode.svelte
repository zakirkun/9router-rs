<script>
  import { Handle, Position } from "@xyflow/svelte";

  let { data } = $props();

  let powering = $derived((data.activeCount || 0) > 0);
</script>

<div
  class={`relative z-[1] flex items-center justify-center px-5 py-3 rounded-[16px] border min-w-[130px] ${
    powering
      ? "topology-router-core border-primary bg-gradient-to-br from-primary/25 via-amber-400/20 to-cyan-400/25"
      : "border-border bg-surface"
  }`}
>
  {#if powering}
    <span aria-hidden="true" class="topology-router-aura"></span>
  {/if}
  <Handle type="source" position={Position.Top} id="top" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="source" position={Position.Bottom} id="bottom" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="source" position={Position.Left} id="left" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="source" position={Position.Right} id="right" class="!bg-transparent !border-0 !w-0 !h-0" />

  <img
    src="/favicon.svg"
    alt="9Router"
    class={`w-6 h-6 mr-2 ${powering ? "topology-router-icon" : ""}`}
    loading="lazy"
    decoding="async"
  />
  <span class={`text-sm font-bold ${powering ? "topology-router-label text-primary" : "text-text-main"}`}>
    9Router
  </span>
  {#if data.activeCount > 0}
    <span class="topology-router-badge ml-2 px-1.5 py-0.5 rounded-full bg-brand-600 text-white text-xs font-bold tabular-nums">
      {data.activeCount}
    </span>
  {/if}
</div>
