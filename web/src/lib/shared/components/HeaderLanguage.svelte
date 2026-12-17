<script>
  import { getPreferredLocale } from "$lib/i18n/preference";
  import { LOCALE_FLAGS } from "$lib/shared/constants/locales";
  import LanguageSwitcher from "./LanguageSwitcher.svelte";

  let open = $state(false);
  let locale = $state("en");

  $effect(() => {
    void open;
    locale = getPreferredLocale();
  });
</script>

<button
  type="button"
  onclick={() => (open = true)}
  class="flex size-8 items-center justify-center rounded-full text-text-muted hover:text-text-main hover:bg-white/45 dark:hover:bg-white/8 transition-all"
  title="Language"
  aria-label="Change language"
  aria-haspopup="dialog"
  aria-expanded={open}
  data-i18n-skip="true"
>
  <span class="text-lg leading-none">{LOCALE_FLAGS[locale] || "🌐"}</span>
</button>

<LanguageSwitcher
  hideTrigger
  isOpen={open}
  onClose={(next) => {
    open = false;
    if (next) locale = next;
  }}
/>
