<script lang="ts">
  import '../app.css';
  import { onMount } from 'svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import { i18n } from '$lib/stores/i18n.svelte';
  import ToastHost from '$lib/components/ToastHost.svelte';
  import CommandPalette from '$lib/components/CommandPalette.svelte';

  let { children } = $props();

  onMount(() => {
    theme.init();
    void i18n.init();
  });
</script>

{@render children()}
<CommandPalette />
<ToastHost />
