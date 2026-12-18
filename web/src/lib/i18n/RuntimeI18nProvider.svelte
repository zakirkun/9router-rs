<script>
  import { onMount } from "svelte";
  import { page } from "$app/state";
  import { initRuntimeI18n, onLocaleChange, reloadTranslations } from "./runtime";
  import { getPreferredLocale } from "./preference";

  let { children } = $props();

  let lastPath = page.url.pathname;

  onMount(() => {
    let active = true;
    initRuntimeI18n()
      .then(() => {
        if (active) {
          document.documentElement.lang = getPreferredLocale();
        }
      })
      .catch(() => {});
    document.documentElement.lang = getPreferredLocale();
    const unsubscribe = onLocaleChange(() => {
      if (active) {
        document.documentElement.lang = getPreferredLocale();
      }
    });
    return () => {
      active = false;
      unsubscribe();
    };
  });

  $effect(() => {
    const pathname = page.url.pathname;
    if (!pathname || lastPath === pathname) return;
    lastPath = pathname;
    if (getPreferredLocale() === "en") return;

    let raf2;
    const raf1 = requestAnimationFrame(() => {
      raf2 = requestAnimationFrame(() => {
        reloadTranslations();
      });
    });
    return () => {
      cancelAnimationFrame(raf1);
      if (raf2) cancelAnimationFrame(raf2);
    };
  });
</script>

{@render children?.()}
