<script lang="ts">
  import {
    getModelIconSrc,
    getProviderIconSrc,
    markProviderIconMissing,
    providerMonogram
  } from '$lib/providerIcon';

  let {
    providerId = '',
    modelId = '',
    src = null,
    label = '',
    size = 20,
    class: className = ''
  }: {
    providerId?: string | null;
    modelId?: string | null;
    /** Pre-resolved icon URL (e.g. from `/api/public/status`). */
    src?: string | null;
    label?: string;
    size?: number;
    class?: string;
  } = $props();

  let errored = $state(false);
  let lastSrc = $state<string | null>(null);

  let effectiveSrc = $derived(
    src ?? (modelId ? getModelIconSrc(providerId, modelId) : getProviderIconSrc(providerId))
  );

  $effect(() => {
    if (effectiveSrc !== lastSrc) {
      lastSrc = effectiveSrc;
      errored = false;
    }
  });

  let monogram = $derived(providerMonogram(label || providerId || modelId));
  let radius = $derived(Math.max(4, Math.round(size * 0.24)));
</script>

{#if effectiveSrc && !errored}
  <img
    src={effectiveSrc}
    alt=""
    aria-hidden="true"
    width={size}
    height={size}
    loading="lazy"
    decoding="async"
    class="provider-mark shrink-0 object-contain {className}"
    style="width: {size}px; height: {size}px; border-radius: {radius}px;"
    onerror={() => {
      markProviderIconMissing(effectiveSrc);
      errored = true;
    }}
  />
{:else}
  <span
    aria-hidden="true"
    class="provider-mark-fallback inline-flex shrink-0 items-center justify-center border border-border bg-panel-subtle font-mono font-semibold text-ink-secondary {className}"
    style="width: {size}px; height: {size}px; border-radius: {radius}px; font-size: {Math.max(
      8,
      Math.floor(size * 0.4)
    )}px;"
  >
    {monogram}
  </span>
{/if}
