<script>
  import { SvelteFlow, Controls } from "@xyflow/svelte";
  import "@xyflow/svelte/dist/style.css";
  import { AI_PROVIDERS } from "$lib/shared/constants/providers";
  import { getProviderIconSrc } from "$lib/shared/utils/providerIcon";
  import TopologyProviderNode from "./TopologyProviderNode.svelte";
  import TopologyRouterNode from "./TopologyRouterNode.svelte";
  import TopologyEdge from "./TopologyEdge.svelte";
  import TopologyFitHelper from "./TopologyFitHelper.svelte";

  const nodeTypes = { provider: TopologyProviderNode, router: TopologyRouterNode };
  const edgeTypes = { topology: TopologyEdge };
  const fitOpts = { padding: 0.2, duration: 200 };

  function getProviderConfig(providerId) {
    return AI_PROVIDERS[providerId] || { color: "#6b7280", name: providerId };
  }

  function buildLayout(providers, activeSet, errorSet, reduceMotion = false) {
    const nodeW = 180;
    const nodeH = 30;
    const routerW = 120;
    const routerH = 44;
    const nodeGap = 24;

    const count = providers.length;
    const minRx = ((nodeW + nodeGap) * count) / (2 * Math.PI);
    const rx = Math.max(320, minRx);
    const ry = Math.max(200, rx * 0.55);

    if (count === 0) {
      return {
        nodes: [{ id: "router", type: "router", position: { x: 0, y: 0 }, data: { activeCount: 0 }, draggable: false }],
        edges: [],
      };
    }

    const nodes = [];
    const edges = [];

    nodes.push({
      id: "router",
      type: "router",
      position: { x: -routerW / 2, y: -routerH / 2 },
      data: { activeCount: activeSet.size },
      draggable: false,
    });

    const edgeStyle = (active, error) => {
      if (error) return "stroke: #ef4444; stroke-width: 2.5; opacity: 0.9;";
      if (active) return "stroke: #22d3ee; stroke-width: 3.5; opacity: 1;";
      return "stroke: var(--color-border); stroke-width: 1; opacity: 0.6;";
    };

    providers.forEach((p, i) => {
      const config = getProviderConfig(p.provider);
      const active = activeSet.has(p.provider?.toLowerCase());
      const error = !active && errorSet.has(p.provider?.toLowerCase());
      const nodeId = `provider-${p.provider}`;
      const data = {
        label: (config.name !== p.provider ? config.name : null) || p.nodeName || p.name || p.provider,
        color: config.color || "#6b7280",
        imageUrl: getProviderIconSrc(p.provider),
        textIcon: config.textIcon || (p.provider || "?").slice(0, 2).toUpperCase(),
        active,
      };

      const angle = -Math.PI / 2 + (2 * Math.PI * i) / count;
      const cx = rx * Math.cos(angle);
      const cy = ry * Math.sin(angle);

      let sourceHandle, targetHandle;
      if (Math.abs(angle + Math.PI / 2) < Math.PI / 4 || Math.abs(angle - 3 * Math.PI / 2) < Math.PI / 4) {
        sourceHandle = "top";
        targetHandle = "bottom";
      } else if (Math.abs(angle - Math.PI / 2) < Math.PI / 4) {
        sourceHandle = "bottom";
        targetHandle = "top";
      } else if (cx > 0) {
        sourceHandle = "right";
        targetHandle = "left";
      } else {
        sourceHandle = "left";
        targetHandle = "right";
      }

      nodes.push({
        id: nodeId,
        type: "provider",
        position: { x: cx - nodeW / 2, y: cy - nodeH / 2 },
        data,
        draggable: false,
      });

      edges.push({
        id: `e-${nodeId}`,
        type: "topology",
        source: "router",
        sourceHandle,
        target: nodeId,
        targetHandle,
        animated: false,
        data: { active, reduceMotion },
        style: edgeStyle(active, error),
      });
    });

    return { nodes, edges };
  }

  let { providers = [], activeProviders = [], errorProvider = "" } = $props();

  let reduceMotion = $state(false);
  let containerEl = $state(null);

  $effect(() => {
    const query = window.matchMedia("(prefers-reduced-motion: reduce)");
    const update = () => (reduceMotion = query.matches);
    update();
    query.addEventListener?.("change", update);
    return () => query.removeEventListener?.("change", update);
  });

  let layout = $derived.by(() => {
    const activeSet = new Set(activeProviders.map((id) => id.toLowerCase()));
    const errorSet = new Set(errorProvider ? [errorProvider.toLowerCase()] : []);
    return buildLayout(providers, activeSet, errorSet, reduceMotion);
  });

  let nodes = $state.raw([]);
  let edges = $state.raw([]);

  $effect(() => {
    nodes = layout.nodes;
    edges = layout.edges;
  });

  let providersKey = $derived(providers.map((p) => p.provider).sort().join(","));
</script>

<div bind:this={containerEl} class="h-[320px] w-full min-w-0 rounded-[14px] lg-surface lg-pane-flow sm:h-[480px]">
  {#if providers.length === 0}
    <div class="h-full flex items-center justify-center text-text-muted text-sm">
      No providers connected
    </div>
  {:else}
    {#key providersKey}
      <SvelteFlow
        bind:nodes
        bind:edges
        {nodeTypes}
        {edgeTypes}
        fitView
        fitViewOptions={fitOpts}
        minZoom={0.1}
        maxZoom={2}
        proOptions={{ hideAttribution: true }}
        panOnDrag
        zoomOnScroll
        zoomOnPinch
        zoomOnDoubleClick
        preventScrolling={false}
        nodesDraggable={false}
        nodesConnectable={false}
        elementsSelectable={false}
      >
        <Controls showLock={false} class="react-flow-controls-custom" />
        <TopologyFitHelper nodeCount={nodes.length} {containerEl} />
      </SvelteFlow>
    {/key}
  {/if}
  <div class="mt-2 flex flex-wrap items-center gap-3 px-1 text-[11px] text-text-muted">
    <span class="inline-flex items-center gap-1.5"><span class="h-1.5 w-4 rounded-full bg-gradient-to-r from-primary to-cyan-400"></span>Active</span>
    <span class="inline-flex items-center gap-1.5"><span class="h-1.5 w-4 rounded-full bg-red-500"></span>Error</span>
    <span class="inline-flex items-center gap-1.5"><span class="h-1.5 w-4 rounded-full bg-border"></span>Idle</span>
  </div>
</div>
