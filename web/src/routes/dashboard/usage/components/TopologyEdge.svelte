<script>
  import { BaseEdge, getBezierPath } from "@xyflow/svelte";

  const KAME_PARTICLE_COUNT = 3;
  const SPARK_COUNT = 2;

  let {
    id,
    sourceX,
    sourceY,
    targetX,
    targetY,
    sourcePosition,
    targetPosition,
    style = "",
    data = {},
  } = $props();

  let edgePath = $derived(
    getBezierPath({
      sourceX,
      sourceY,
      sourcePosition,
      targetX,
      targetY,
      targetPosition,
    })[0]
  );

  let active = $derived(!!data?.active);
  let reduceMotion = $derived(!!data?.reduceMotion);
  let gradientId = $derived(`topology-gradient-${id}`);
</script>

{#if !active}
  <BaseEdge {id} path={edgePath} {style} />
{:else}
  <g class="topology-edge-electric">
    <defs>
      <linearGradient
        id={gradientId}
        gradientUnits="userSpaceOnUse"
        x1={sourceX}
        y1={sourceY}
        x2={targetX}
        y2={targetY}
      >
        <stop offset="0%" stop-color="var(--color-primary)" />
        <stop offset="55%" stop-color="#fbbf24" />
        <stop offset="100%" stop-color="#22d3ee" />
      </linearGradient>
    </defs>

    <path
      d={edgePath}
      fill="none"
      stroke={`url(#${gradientId})`}
      stroke-width={10}
      stroke-opacity={0.32}
      stroke-linecap="round"
      class={reduceMotion ? undefined : "topology-edge-halo"}
    />
    <path
      d={edgePath}
      fill="none"
      stroke={`url(#${gradientId})`}
      stroke-width={5}
      stroke-opacity={0.9}
      stroke-linecap="round"
      class={reduceMotion ? undefined : "topology-edge-plasma"}
    />
    <BaseEdge
      {id}
      path={edgePath}
      style="stroke: #f8fafc; stroke-width: 2.4; opacity: 1;"
      class={reduceMotion ? undefined : "topology-edge-kame"}
    />

    {#if !reduceMotion}
      {#each Array.from({ length: KAME_PARTICLE_COUNT }, (_, i) => i) as i (`${id}-p-${i}`)}
        <circle
          r={i % 2 === 0 ? 4 : 2.5}
          fill={i % 3 === 0 ? "#fde047" : i % 3 === 1 ? "#67e8f9" : "#fff"}
          opacity={0.95}
        >
          <animateMotion dur={`${0.4 + i * 0.08}s`} repeatCount="indefinite" path={edgePath} begin={`${i * 0.09}s`} />
        </circle>
      {/each}

      {#each Array.from({ length: SPARK_COUNT }, (_, i) => i) as i (`${id}-s-${i}`)}
        <circle r={1.8} fill="#e0f2fe" opacity={0}>
          <animate
            attributeName="opacity"
            values="0;1;0;0;1;0"
            dur={`${0.35 + (i % 3) * 0.1}s`}
            begin={`${i * 0.07}s`}
            repeatCount="indefinite"
          />
          <animateMotion dur={`${0.28 + i * 0.05}s`} repeatCount="indefinite" path={edgePath} begin={`${i * 0.11}s`} />
        </circle>
      {/each}
    {/if}
  </g>
{/if}
