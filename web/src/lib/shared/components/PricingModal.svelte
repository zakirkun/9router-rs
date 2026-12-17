<script>
  import { getDefaultPricing } from "open-sse/providers/pricing.js";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";

  let { isOpen = false, onClose, onSave } = $props();

  let pricingData = $state({});
  let loading = $state(true);
  let saving = $state(false);
  let panelEl = $state(null);

  useDialogBehavior(() => ({ isOpen, onClose, panel: panelEl }));

  async function loadPricing() {
    loading = true;
    try {
      const response = await fetch("/api/pricing");
      if (response.ok) {
        const data = await response.json();
        pricingData = data;
      } else {
        pricingData = getDefaultPricing();
      }
    } catch (error) {
      console.error("Failed to load pricing:", error);
      pricingData = getDefaultPricing();
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    if (isOpen) {
      loadPricing();
    }
  });

  function handlePricingChange(provider, model, field, value) {
    const numValue = parseFloat(value);
    if (isNaN(numValue) || numValue < 0) return;

    const newData = { ...pricingData };
    if (!newData[provider]) newData[provider] = {};
    if (!newData[provider][model]) newData[provider][model] = {};
    newData[provider] = {
      ...newData[provider],
      [model]: {
        ...newData[provider][model],
        [field]: numValue,
      },
    };
    pricingData = newData;
  }

  async function handleSave() {
    saving = true;
    try {
      const response = await fetch("/api/pricing", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(pricingData),
      });

      if (response.ok) {
        onSave?.();
        onClose?.();
      } else {
        const error = await response.json();
        alert(`Failed to save pricing: ${error.error}`);
      }
    } catch (error) {
      console.error("Failed to save pricing:", error);
      alert("Failed to save pricing");
    } finally {
      saving = false;
    }
  }

  async function handleReset() {
    if (!confirm("Reset all pricing to defaults? This cannot be undone.")) return;

    try {
      const response = await fetch("/api/pricing", { method: "DELETE" });
      if (response.ok) {
        pricingData = getDefaultPricing();
      }
    } catch (error) {
      console.error("Failed to reset pricing:", error);
      alert("Failed to reset pricing");
    }
  }

  const pricingFields = ["input", "output", "cached", "reasoning", "cache_creation"];
  let allProviders = $derived(Object.keys(pricingData).sort());
</script>

{#if isOpen}
  <div class="fixed inset-0 z-50 flex items-center justify-center p-4">
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div class="absolute inset-0 lg-scrim" onclick={onClose} aria-hidden="true"></div>
    <div
      bind:this={panelEl}
      role="dialog"
      aria-modal="true"
      aria-label="Pricing Configuration"
      tabindex={-1}
      class="relative lg-glass-strong rounded-[28px] lg-materialize max-w-6xl w-full max-h-[90vh] overflow-hidden flex flex-col"
    >
      <div class="p-4 border-b border-border flex items-center justify-between">
        <h2 class="text-xl font-semibold">Pricing Configuration</h2>
        <button
          type="button"
          onclick={onClose}
          aria-label="Close pricing configuration"
          class="p-1.5 rounded-full text-text-muted hover:text-text-main hover:bg-white/45 dark:hover:bg-white/8 text-2xl leading-none"
        >
          ×
        </button>
      </div>

      <div class="flex-1 overflow-auto p-4">
        {#if loading}
          <div class="text-center py-8 text-text-muted">Loading pricing data...</div>
        {:else}
          <div class="space-y-6">
            <div class="bg-surface-2 border border-border rounded-lg p-3 text-sm">
              <p class="font-medium mb-1">Pricing Rates Format</p>
              <p class="text-text-muted">
                All rates are in <strong>dollars per million tokens</strong> ($/1M tokens).
                Example: Input rate of 2.50 means $2.50 per 1,000,000 input tokens.
              </p>
            </div>

            {#each allProviders as provider (provider)}
              {@const models = Object.keys(pricingData[provider] || {}).sort()}
              <div class="border border-border rounded-lg overflow-hidden">
                <div class="bg-surface-2 px-4 py-2 font-semibold text-sm">
                  {provider.toUpperCase()}
                </div>
                <div class="overflow-x-auto">
                  <table class="w-full text-sm">
                    <thead class="bg-surface-2 text-text-muted uppercase text-xs">
                      <tr>
                        <th class="px-3 py-2 text-left">Model</th>
                        <th class="px-3 py-2 text-right">Input</th>
                        <th class="px-3 py-2 text-right">Output</th>
                        <th class="px-3 py-2 text-right">Cached</th>
                        <th class="px-3 py-2 text-right">Reasoning</th>
                        <th class="px-3 py-2 text-right">Cache Creation</th>
                      </tr>
                    </thead>
                    <tbody class="divide-y divide-border">
                      {#each models as model (model)}
                        <tr class="hover:bg-surface-2/50">
                          <td class="px-3 py-2 font-medium">{model}</td>
                          {#each pricingFields as field (field)}
                            <td class="px-3 py-2">
                              <input
                                type="number"
                                step="0.01"
                                min="0"
                                aria-label={`${model} ${field} rate`}
                                value={pricingData[provider][model][field] || 0}
                                oninput={(e) => handlePricingChange(provider, model, field, e.currentTarget.value)}
                                class="w-20 px-2 py-1 text-right bg-surface border border-border rounded focus:outline-none focus:border-primary"
                              />
                            </td>
                          {/each}
                        </tr>
                      {/each}
                    </tbody>
                  </table>
                </div>
              </div>
            {/each}

            {#if allProviders.length === 0}
              <div class="text-center py-8 text-text-muted">
                No pricing data available
              </div>
            {/if}
          </div>
        {/if}
      </div>

      <div class="p-4 border-t border-border flex items-center justify-between gap-2">
        <button
          type="button"
          onclick={handleReset}
          class="px-4 py-2 text-sm text-red-700 dark:text-red-400 hover:bg-red-500/10 rounded border border-red-500/20 transition-colors"
          disabled={saving}
        >
          Reset to Defaults
        </button>
        <div class="flex gap-2">
          <button
            type="button"
            onclick={onClose}
            class="px-4 py-2 text-sm text-text-muted hover:text-text-main border border-border rounded transition-colors"
            disabled={saving}
          >
            Cancel
          </button>
          <button
            type="button"
            onclick={handleSave}
            class="px-4 py-2 text-sm bg-[#e56a4a] text-white rounded hover:bg-[#c24a2f] transition-colors disabled:opacity-50"
            disabled={saving}
          >
            {saving ? "Saving..." : "Save Changes"}
          </button>
        </div>
      </div>
    </div>
  </div>
{/if}
