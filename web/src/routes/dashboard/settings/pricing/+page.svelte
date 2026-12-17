<script>
  import { untrack } from "svelte";
  import Card from "$lib/shared/components/Card.svelte";
  import { Button } from "$lib/shared/components";
  import PricingModal from "$lib/shared/components/PricingModal.svelte";

  let showModal = $state(false);
  let currentPricing = $state(null);
  let loading = $state(true);

  async function loadPricing() {
    loading = true;
    try {
      const response = await fetch("/api/pricing");
      if (response.ok) {
        currentPricing = await response.json();
      }
    } catch (error) {
      console.error("Failed to load pricing:", error);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    untrack(() => {
      loadPricing();
    });
  });

  function handlePricingUpdated() {
    loadPricing();
  }

  let modelCount = $derived.by(() => {
    if (!currentPricing) return 0;
    let count = 0;
    for (const provider in currentPricing) {
      count += Object.keys(currentPricing[provider]).length;
    }
    return count;
  });

  let providers = $derived(currentPricing ? Object.keys(currentPricing).sort() : []);
</script>

<div class="max-w-5xl mx-auto space-y-6">
  <!-- Header -->
  <div class="flex items-center justify-between gap-4">
    <div>
      <h2 class="text-2xl font-semibold tracking-tight">Pricing Settings</h2>
      <p class="text-text-muted mt-1">
        Configure pricing rates for cost tracking and calculations
      </p>
    </div>
    <Button icon="edit" onClick={() => (showModal = true)}>
      Edit Pricing
    </Button>
  </div>

  <!-- Quick Stats -->
  <div class="grid grid-cols-1 md:grid-cols-3 gap-4">
    <Card class="p-4">
      <div class="text-text-muted text-sm uppercase font-semibold">Total Models</div>
      <div class="text-2xl font-bold mt-1 tabular-nums">
        {loading ? "..." : modelCount}
      </div>
    </Card>
    <Card class="p-4">
      <div class="text-text-muted text-sm uppercase font-semibold">Providers</div>
      <div class="text-2xl font-bold mt-1 tabular-nums">
        {loading ? "..." : providers.length}
      </div>
    </Card>
    <Card class="p-4">
      <div class="text-text-muted text-sm uppercase font-semibold">Status</div>
      <div class="text-2xl font-bold mt-1 text-success">
        {loading ? "..." : "Active"}
      </div>
    </Card>
  </div>

  <!-- Info Section -->
  <Card class="p-6">
    <h2 class="text-xl font-semibold mb-4">How Pricing Works</h2>
    <div class="space-y-3 text-sm text-text-muted">
      <p>
        <strong>Cost Calculation:</strong> Costs are calculated based on token usage and pricing rates.
        Each request's cost is determined by: (input_tokens × input_rate) + (output_tokens × output_rate) + (cached_tokens × cached_rate)
      </p>
      <p>
        <strong>Pricing Format:</strong> All rates are in <strong>dollars per million tokens</strong> ($/1M tokens).
        Example: An input rate of 2.50 means $2.50 per 1,000,000 input tokens.
      </p>
      <p>
        <strong>Token Types:</strong>
      </p>
      <ul class="list-disc list-inside ml-4 space-y-1">
        <li><strong>Input:</strong> Standard prompt tokens</li>
        <li><strong>Output:</strong> Completion/response tokens</li>
        <li><strong>Cached:</strong> Cached input tokens (typically 50% of input rate)</li>
        <li><strong>Reasoning:</strong> Special reasoning/thinking tokens (fallback to output rate)</li>
        <li><strong>Cache Creation:</strong> Tokens used to create cache entries (fallback to input rate)</li>
      </ul>
      <p>
        <strong>Custom Pricing:</strong> You can override default pricing for specific models.
        Reset to defaults anytime to restore standard rates.
      </p>
    </div>
  </Card>

  <!-- Current Pricing Preview -->
  <Card class="p-6">
    <div class="flex items-center justify-between mb-4">
      <h2 class="text-xl font-semibold">Current Pricing Overview</h2>
      <button
        type="button"
        onclick={() => (showModal = true)}
        class="text-primary hover:underline text-sm"
      >
        View Full Details
      </button>
    </div>

    {#if loading}
      <div class="text-center py-4 text-text-muted">Loading pricing data...</div>
    {:else if currentPricing}
      {@const providerKeys = Object.keys(currentPricing)}
      <div class="space-y-3">
        {#each providerKeys.slice(0, 5) as provider (provider)}
          <div class="text-sm">
            <span class="font-semibold">{provider.toUpperCase()}:</span>{" "}
            <span class="text-text-muted">
              {Object.keys(currentPricing[provider]).length} models
            </span>
          </div>
        {/each}
        {#if providerKeys.length > 5}
          <div class="text-sm text-text-muted">
            + {providerKeys.length - 5} more providers
          </div>
        {/if}
      </div>
    {:else}
      <div class="text-text-muted">No pricing data available</div>
    {/if}
  </Card>

  {#if showModal}
    <PricingModal
      isOpen={showModal}
      onClose={() => (showModal = false)}
      onSave={handlePricingUpdated}
    />
  {/if}
</div>
