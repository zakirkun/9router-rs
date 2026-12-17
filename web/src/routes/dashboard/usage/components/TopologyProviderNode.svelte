<script>
  import { Handle, Position } from "@xyflow/svelte";
  import { markProviderIconMissing } from "$lib/shared/utils/providerIcon";

  let { data } = $props();

  let imgError = $state(false);
  let label = $derived(data.label);
  let color = $derived(data.color);
  let imageUrl = $derived(data.imageUrl);
  let textIcon = $derived(data.textIcon);
  let active = $derived(data.active);
</script>

<div
  class="flex items-center gap-2.5 px-4 py-2.5 rounded-[14px] border bg-surface transition-[border-color,box-shadow] duration-300"
  style={`border-color: ${active ? color : "var(--color-border)"}; box-shadow: ${active ? `0 0 0 3px ${color}18, 0 0 22px ${color}38` : "none"}; min-width: 150px;`}
>
  <Handle type="target" position={Position.Top} id="top" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="target" position={Position.Bottom} id="bottom" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="target" position={Position.Left} id="left" class="!bg-transparent !border-0 !w-0 !h-0" />
  <Handle type="target" position={Position.Right} id="right" class="!bg-transparent !border-0 !w-0 !h-0" />

  <div
    class="w-8 h-8 rounded-md flex items-center justify-center shrink-0"
    style={`background-color: ${color}15;`}
  >
    {#if imageUrl && !imgError}
      <img
        src={imageUrl}
        alt={label}
        class="w-6 h-6 rounded-sm object-contain"
        loading="lazy"
        decoding="async"
        onerror={() => {
          const m = imageUrl?.match(/^\/providers\/([^/]+)\.png$/i);
          if (m) markProviderIconMissing(m[1]);
          imgError = true;
        }}
      />
    {:else}
      <span class="text-sm font-bold" style={`color: ${color};`}>{textIcon}</span>
    {/if}
  </div>

  <span class="text-sm font-medium truncate" style={`color: ${active ? color : "var(--color-text-main)"};`}>
    {label}
  </span>
  <span class="sr-only">{active ? "Active" : "Idle"}</span>

  {#if active}
    <span class="relative flex h-2 w-2 shrink-0">
      <span class="animate-ping absolute inline-flex h-full w-full rounded-full opacity-60" style={`background-color: ${color};`}></span>
      <span class="relative inline-flex h-2 w-2 rounded-full" style={`background-color: ${color};`}></span>
    </span>
  {/if}
</div>
