<script>
  import { onMount } from "svelte";

  const IDLE_TIMEOUT_MS = 4000;
  const FALLBACK_DELAY_MS = 2500;

  let { gaId = "" } = $props();

  onMount(() => {
    if (!gaId || typeof window === "undefined") return;
    const inject = () => {
      if (document.querySelector(`script[src*="gtag/js?id=${gaId}"]`)) return;
      const s = document.createElement("script");
      s.async = true;
      s.src = `https://www.googletagmanager.com/gtag/js?id=${encodeURIComponent(gaId)}`;
      document.head.appendChild(s);
      window.dataLayer = window.dataLayer || [];
      window.gtag = function () {
        window.dataLayer.push(arguments);
      };
      window.gtag("js", new Date());
      window.gtag("config", gaId);
    };
    if ("requestIdleCallback" in window) {
      const id = window.requestIdleCallback(inject, { timeout: IDLE_TIMEOUT_MS });
      return () => window.cancelIdleCallback(id);
    }
    const timer = setTimeout(inject, FALLBACK_DELAY_MS);
    return () => clearTimeout(timer);
  });
</script>
