<script>
  import Spinner from "./Spinner.svelte";
  import PageLoading from "./PageLoading.svelte";
  import Skeleton from "./Skeleton.svelte";
  import CardSkeleton from "./CardSkeleton.svelte";

  let { type = "spinner", ...rest } = $props();
</script>

{#if type === "page"}
  <PageLoading {...rest} />
{:else if type === "skeleton"}
  <Skeleton {...rest} />
{:else if type === "card"}
  <CardSkeleton {...rest} />
{:else}
  <Spinner {...rest} />
{/if}
