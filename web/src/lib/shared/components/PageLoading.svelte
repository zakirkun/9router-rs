<script>
  import Spinner from "./Spinner.svelte";

  let { message = "Loading..." } = $props();
</script>

<div class="fixed inset-0 z-50 flex flex-col items-center justify-center bg-bg">
  <Spinner size="xl" />
  <p class="mt-4 text-text-muted">{message}</p>
</div>
