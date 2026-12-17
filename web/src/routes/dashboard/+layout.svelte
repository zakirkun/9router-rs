<script>
  import DashboardLayout from "$lib/shared/components/layouts/DashboardLayout.svelte";

  let { children } = $props();
</script>

<DashboardLayout>
  {@render children?.()}
</DashboardLayout>
