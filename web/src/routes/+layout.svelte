<script lang="ts">
  import '../app.css';
  import { onMount } from 'svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import ToastHost from '$lib/components/ToastHost.svelte';

  let { children } = $props();

  onMount(() => {
    theme.init();
  });
</script>

{@render children()}
<ToastHost />
