<script>
  import Card from "./Card.svelte";

  const FIELD_SCHEMA = {
    mode:             { label: "Mode",       format: (v) => v },
    defaultModel:     { label: "Model",      format: (v) => v, mono: true },
    baseUrl:          { label: "Endpoint",   format: (v) => v, isLink: true, mono: true },
    costPerQuery:     { label: "Cost / call", format: (v) => (v === 0 ? "Free" : `$${v.toFixed(4)}`) },
    pricingUrl:       { label: "Pricing",    format: () => "View pricing", isLink: true },
    freeTier:         { label: "Free tier",  format: (v) => v },
    freeMonthlyQuota: { label: "Free quota",  format: (v) => (v === 0 ? "—" : v >= 999999 ? "Unlimited" : `${v.toLocaleString()} / mo`) },
    searchTypes:      { label: "Types",      format: (v) => v.join(", ") },
    formats:          { label: "Formats",    format: (v) => v.join(", ") },
    maxMaxResults:    { label: "Max results", format: (v) => v },
    maxCharacters:    { label: "Max chars",  format: (v) => v.toLocaleString() },
  };

  let { config = null, provider = null, title = "Provider Info" } = $props();

  const rows = $derived(
    config
      ? Object.entries(FIELD_SCHEMA)
          .filter(([key]) => config[key] !== undefined && config[key] !== null && config[key] !== "")
          .map(([key, schema]) => ({
            key,
            label: schema.label,
            value: schema.format(config[key]),
            isLink: schema.isLink,
            mono: schema.mono,
            raw: config[key],
          }))
      : []
  );

  const signupUrl = $derived(provider?.notice?.apiKeyUrl || provider?.website);
  const noticeText = $derived(provider?.notice?.text);
</script>

{#if config}
  <Card>
    <div class="flex items-center justify-between mb-3">
      <h2 class="text-lg font-semibold">{title}</h2>
      {#if signupUrl}
        <a
          href={signupUrl}
          target="_blank"
          rel="noopener noreferrer"
          class="text-xs text-primary hover:underline inline-flex items-center gap-1"
        >
          <span class="material-symbols-outlined text-sm">open_in_new</span>
          Get API Key
        </a>
      {/if}
    </div>
    <div class="grid grid-cols-1 sm:grid-cols-2 gap-x-6 gap-y-2">
      {#each rows as r (r.key)}
        <div class="flex items-center gap-3 min-w-0">
          <span class="text-xs text-text-muted w-28 shrink-0">{r.label}</span>
          {#if r.isLink}
            <a
              href={r.raw}
              target="_blank"
              rel="noopener noreferrer"
              class={`text-sm text-primary hover:underline truncate ${r.mono ? "font-mono" : ""}`}
            >
              {r.value}
            </a>
          {:else}
            <span class={`text-sm text-text-main truncate ${r.mono ? "font-mono" : ""}`}>
              {r.value}
            </span>
          {/if}
        </div>
      {/each}
      {#if noticeText}
        <div class="flex items-start gap-3 min-w-0 sm:col-span-2">
          <span class="text-xs text-text-muted w-28 shrink-0 mt-0.5">Notice</span>
          <span class="text-sm text-text-main leading-relaxed">{noticeText}</span>
        </div>
      {/if}
    </div>
  </Card>
{/if}
