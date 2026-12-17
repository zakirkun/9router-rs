<script>
  import { page } from "$app/state";
  import ToolDetailClient from "./ToolDetailClient.svelte";
</script>

<ToolDetailClient toolId={page.params.toolId} machineId="" />
