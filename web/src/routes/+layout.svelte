<script>
  import "../app.css";
  import ThemeProvider from "$lib/shared/components/ThemeProvider.svelte";
  import RuntimeI18nProvider from "$lib/i18n/RuntimeI18nProvider.svelte";
  import DeferredGoogleAnalytics from "$lib/shared/components/DeferredGoogleAnalytics.svelte";

  let { children } = $props();
</script>

<ThemeProvider>
  <RuntimeI18nProvider>
    {@render children?.()}
  </RuntimeI18nProvider>
</ThemeProvider>
<DeferredGoogleAnalytics gaId="G-LC959F603F" />
