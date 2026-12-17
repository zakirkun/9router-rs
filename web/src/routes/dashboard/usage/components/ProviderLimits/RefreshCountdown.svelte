<script>
  let countdown = $state(60);

  $effect(() => {
    let id = null;
    const start = () => {
      if (!id) {
        id = setInterval(() => {
          countdown = countdown <= 1 ? 60 : countdown - 1;
        }, 1000);
      }
    };
    const stop = () => {
      if (id) {
        clearInterval(id);
        id = null;
      }
    };
    const onVisibilityChange = () => (document.hidden ? stop() : start());
    if (!document.hidden) start();
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  });
</script>

<span class="text-[10px] text-text-muted tabular-nums">({countdown}s)</span>
