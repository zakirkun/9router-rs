<script>
  import { CAPACITY_META } from "$lib/shared/constants/models";
  import Tooltip from "./Tooltip.svelte";

  let {
    caps = null,
    class: className = "",
    className: classNameProp = "",
    colorOverride = undefined,
    size = 16,
  } = $props();

  const active = $derived(caps ? Object.keys(CAPACITY_META).filter((k) => caps[k]) : []);
</script>

{#if active.length > 0}
  <span class={`inline-flex items-center gap-0.5 ${className} ${classNameProp}`.trim()}>
    {#each active as k (k)}
      <Tooltip text={`${CAPACITY_META[k].label} — ${CAPACITY_META[k].desc}`}>
        <span
          class={`material-symbols-outlined leading-none cursor-help ${colorOverride || CAPACITY_META[k].color}`}
          style={`font-size: ${size}px`}
        >
          {CAPACITY_META[k].icon}
        </span>
      </Tooltip>
    {/each}
  </span>
{/if}
