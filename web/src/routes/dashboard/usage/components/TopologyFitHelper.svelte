<script>
  import { useSvelteFlow } from "@xyflow/svelte";

  const fitOpts = { padding: 0.2, duration: 200 };

  let { nodeCount = 0, containerEl = null } = $props();

  const flow = useSvelteFlow();

  $effect(() => {
    void nodeCount;
    const id = setTimeout(() => {
      flow.fitView(fitOpts).catch(() => {});
    }, 50);
    return () => clearTimeout(id);
  });

  $effect(() => {
    const el = containerEl;
    if (!el) return;
    let timer;
    const ro = new ResizeObserver(() => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        flow.fitView(fitOpts).catch(() => {});
      }, 120);
    });
    ro.observe(el);
    return () => {
      clearTimeout(timer);
      ro.disconnect();
    };
  });
</script>
