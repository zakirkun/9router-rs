<script>
  import Input from "$lib/shared/components/Input.svelte";
  import Select from "$lib/shared/components/Select.svelte";

  let { data, onChange } = $props();
</script>

<Select
  label="Deployment Routing"
  value={data.deploymentMode}
  onChange={(event) => onChange({ ...data, deploymentMode: event.target.value })}
  options={[
    { value: "fixed", label: "Single deployment" },
    { value: "pool", label: "Deployment pool" },
  ]}
/>
{#if data.deploymentMode === "pool"}
  <Input
    label="Deployment Names"
    value={data.deploymentNames}
    onChange={(event) => onChange({ ...data, deploymentNames: event.target.value })}
    hint="Enter the Azure deployment names separated by commas."
  />
{/if}
