<script>
  import { onMount } from "svelte";
  import useThemeStore from "$lib/store/themeStore";

  let { children } = $props();

  onMount(() => {
    useThemeStore.getState().initTheme();
  });
</script>

{@render children?.()}
