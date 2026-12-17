<script>
  import { getProviderIconSrc, markProviderIconMissing } from "$lib/shared/utils/providerIcon";

  let {
    src = undefined,
    providerId = undefined,
    alt = "",
    size = 32,
    class: className = "",
    className: classNameProp = "",
    fallbackText = "?",
    fallbackColor = undefined,
  } = $props();

  function resolveSrc(s, pid) {
    if (pid) return getProviderIconSrc(pid);
    if (!s) return null;
    const m = String(s).match(/^\/providers\/([^/]+)\.png$/i);
    if (m) return getProviderIconSrc(m[1]);
    return s;
  }

  let errored = $state(false);
  let lastSrc = $state(null);

  const effectiveSrc = $derived(resolveSrc(src, providerId));
  const mergedClass = $derived(`${className} ${classNameProp}`.trim());

  $effect(() => {
    if (effectiveSrc !== lastSrc) {
      lastSrc = effectiveSrc;
      errored = false;
    }
  });

  function handleError() {
    const m = effectiveSrc?.match(/^\/providers\/([^/]+)\.png$/i);
    if (m) markProviderIconMissing(m[1]);
    if (providerId) markProviderIconMissing(providerId);
    errored = true;
  }
</script>

{#if !effectiveSrc || errored}
  <span
    class={`inline-flex items-center justify-center font-bold rounded-lg ${mergedClass}`.trim()}
    style={`width: ${size}px; height: ${size}px; ${fallbackColor ? `color: ${fallbackColor};` : ""} font-size: ${Math.max(10, Math.floor(size * 0.38))}px;`}
  >
    {fallbackText}
  </span>
{:else}
  <img
    src={effectiveSrc}
    {alt}
    width={size}
    height={size}
    class={mergedClass}
    loading="lazy"
    decoding="async"
    onerror={handleError}
  />
{/if}
