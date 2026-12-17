import { onDestroy } from "svelte";
import useThemeStore from "$lib/store/themeStore";

// Subscribe to system theme changes
function subscribeToSystemTheme(callback) {
  if (typeof window === "undefined") return () => {};
  const mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");
  mediaQuery.addEventListener("change", callback);
  return () => mediaQuery.removeEventListener("change", callback);
}

// Get current system theme preference
function getSystemThemeSnapshot() {
  if (typeof window === "undefined") return false;
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

export function useTheme() {
  let theme = $state(useThemeStore.getState().theme);
  let systemPrefersDark = $state(getSystemThemeSnapshot());

  const unsubStore = useThemeStore.subscribe((s) => {
    theme = s.theme;
  });

  useThemeStore.getState().initTheme();

  const unsubSystem = subscribeToSystemTheme(() => {
    systemPrefersDark = getSystemThemeSnapshot();
    if (useThemeStore.getState().theme === "system") {
      useThemeStore.getState().initTheme();
    }
  });

  onDestroy(() => {
    unsubStore();
    unsubSystem();
  });

  const isDark = $derived(theme === "dark" || (theme === "system" && systemPrefersDark));

  return {
    get theme() {
      return theme;
    },
    setTheme: (next) => useThemeStore.getState().setTheme(next),
    toggleTheme: () => useThemeStore.getState().toggleTheme(),
    get isDark() {
      return isDark;
    },
  };
}
