<script>
  import { onMount } from "svelte";
  import { LOCALES } from "$lib/i18n/config";
  import { getPreferredLocale, savePreferredLocale } from "$lib/i18n/preference";
  import { reloadTranslations } from "$lib/i18n/runtime";
  import { portal } from "$lib/shared/utils/portal";
  import { useDialogBehavior } from "./useDialogBehavior.svelte.js";

  const getLocaleInfo = (loc) => {
    const locales = {
      "en": { name: "English", flag: "🇺🇸" },
      "vi": { name: "Tiếng Việt", flag: "🇻🇳" },
      "zh-CN": { name: "简体中文", flag: "🇨🇳" },
      "zh-TW": { name: "繁體中文", flag: "🇹🇼" },
      "ja": { name: "日本語", flag: "🇯🇵" },
      "pt-BR": { name: "Português (Brasil)", flag: "🇧🇷" },
      "pt-PT": { name: "Português (Portugal)", flag: "🇵🇹" },
      "ko": { name: "한국어", flag: "🇰🇷" },
      "es": { name: "Español", flag: "🇪🇸" },
      "de": { name: "Deutsch", flag: "🇩🇪" },
      "fr": { name: "Français", flag: "🇫🇷" },
      "he": { name: "עברית", flag: "🇮🇱" },
      "ar": { name: "العربية", flag: "🇸🇦" },
      "ru": { name: "Русский", flag: "🇷🇺" },
      "pl": { name: "Polski", flag: "🇵🇱" },
      "cs": { name: "Čeština", flag: "🇨🇿" },
      "nl": { name: "Nederlands", flag: "🇳🇱" },
      "tr": { name: "Türkçe", flag: "🇹🇷" },
      "uk": { name: "Українська", flag: "🇺🇦" },
      "tl": { name: "Tagalog", flag: "🇵🇭" },
      "id": { name: "Indonesia", flag: "🇮🇩" },
      "th": { name: "ไทย", flag: "🇹🇭" },
      "km": { name: "ខ្មែរ", flag: "🇰🇭" },
      "hi": { name: "हिन्दी", flag: "🇮🇳" },
      "bn": { name: "বাংলা", flag: "🇧🇩" },
      "ur": { name: "اردو", flag: "🇵🇰" },
      "ro": { name: "Română", flag: "🇷🇴" },
      "sv": { name: "Svenska", flag: "🇸🇪" },
      "it": { name: "Italiano", flag: "🇮🇹" },
      "el": { name: "Ελληνικά", flag: "🇬🇷" },
      "hu": { name: "Magyar", flag: "🇭🇺" },
      "fi": { name: "Suomi", flag: "🇫🇮" },
      "da": { name: "Dansk", flag: "🇩🇰" },
      "no": { name: "Norsk", flag: "🇳🇴" },
      "fa": { name: "فارسی", flag: "🇮🇷" },
    };
    return locales[loc] || { name: loc, flag: "🌐" };
  };

  let {
    class: className = "",
    className: classNameProp = "",
    isOpen: controlledOpen = undefined,
    onClose = undefined,
    hideTrigger = false,
  } = $props();

  let locale = $state("en");
  let isPending = $state(false);
  let internalOpen = $state(false);
  let modalEl = $state(null);

  const isControlled = $derived(typeof controlledOpen === "boolean");
  const isOpen = $derived(isControlled ? controlledOpen : internalOpen);

  function setIsOpen(value, nextLocale = locale) {
    if (isControlled) {
      if (!value && onClose) onClose(nextLocale);
    } else {
      internalOpen = value;
    }
  }

  useDialogBehavior(() => ({ isOpen, onClose: () => setIsOpen(false), panel: modalEl }));

  onMount(() => {
    locale = getPreferredLocale();
  });

  $effect(() => {
    document.documentElement.lang = locale;
  });

  $effect(() => {
    if (!isOpen) return;
    function handleClickOutside(event) {
      if (modalEl && !modalEl.contains(event.target)) {
        setIsOpen(false);
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  });

  async function handleSetLocale(nextLocale) {
    if (nextLocale === locale || isPending) return;
    isPending = true;
    try {
      await savePreferredLocale(nextLocale);
      await reloadTranslations();
      locale = nextLocale;
      setIsOpen(false, nextLocale);
    } catch (err) {
      console.error("Failed to set locale:", err);
    } finally {
      isPending = false;
    }
  }
</script>

<div class={`${className} ${classNameProp}`.trim()}>
  {#if !hideTrigger}
    <button
      type="button"
      onclick={() => setIsOpen(!isOpen)}
      disabled={isPending}
      class="flex items-center gap-2 px-3 py-2 rounded-full text-text-muted hover:text-text-main hover:bg-white/45 dark:hover:bg-white/8 transition-colors"
      title="Language"
      aria-label="Change language"
      aria-haspopup="dialog"
      aria-expanded={isOpen}
      data-i18n-skip="true"
    >
      <span class="material-symbols-outlined text-[20px]">language</span>
      <span class="text-sm font-medium">{getLocaleInfo(locale).name}</span>
      <span class="text-lg">{getLocaleInfo(locale).flag}</span>
    </button>
  {/if}

  {#if isOpen}
    <div
      use:portal
      class="fixed inset-0 z-50 flex items-center justify-center p-4"
      data-i18n-skip="true"
    >
      <!-- Overlay -->
      <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
      <div class="absolute inset-0 lg-scrim" onclick={() => setIsOpen(false)}></div>

      <!-- Modal content -->
      <div
        bind:this={modalEl}
        role="dialog"
        aria-modal="true"
        aria-label="Select Language"
        tabindex="-1"
        class="relative w-full lg-glass-strong rounded-[28px] lg-materialize max-w-2xl flex flex-col max-h-[80vh]"
      >
        <!-- Modal header -->
        <div class="flex items-center justify-between p-3 border-b border-border">
          <h2 class="text-lg font-semibold text-text-main">Select Language</h2>
          <button
            type="button"
            onclick={() => setIsOpen(false)}
            class="p-2.5 rounded-full text-text-muted hover:bg-white/45 dark:hover:bg-white/8 transition-colors"
            aria-label="Close"
          >
            <span class="material-symbols-outlined text-[20px]">close</span>
          </button>
        </div>

        <!-- Modal body -->
        <div class="p-6 overflow-y-auto flex-1">
          <div class="grid grid-cols-[repeat(auto-fill,minmax(100px,1fr))] gap-2">
            {#each LOCALES as item (item)}
              {@const active = locale === item}
              {@const info = getLocaleInfo(item)}
              <button
                type="button"
                aria-pressed={active}
                onclick={() => handleSetLocale(item)}
                disabled={isPending}
                class={`flex flex-col items-center justify-start gap-1 px-2 py-3 rounded-lg text-xs font-medium transition-colors w-full ${
                  active
                    ? "bg-primary/15 text-primary ring-2 ring-primary"
                    : "text-text-main hover:bg-black/5 dark:hover:bg-white/5"
                } ${isPending ? "opacity-70 cursor-wait" : ""}`}
                title={info.name}
              >
                <span class="text-2xl">{info.flag}</span>
                <span class="text-center leading-tight line-clamp-2 h-8 flex items-center">{info.name}</span>
                {#if active}
                  <span class="material-symbols-outlined text-sm">check</span>
                {/if}
              </button>
            {/each}
          </div>
        </div>
      </div>
    </div>
  {/if}
</div>
