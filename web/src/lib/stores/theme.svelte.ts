const STORAGE_KEY = '9router_theme';

class ThemeStore {
  mode = $state<'dark' | 'light'>('dark');

  init() {
    if (typeof window === 'undefined') return;
    const saved = window.localStorage.getItem(STORAGE_KEY);
    if (saved === 'light' || saved === 'dark') {
      this.mode = saved;
    } else {
      const prefersDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
      this.mode = prefersDark ? 'dark' : 'light';
    }
    this.apply();
  }

  toggle() {
    this.mode = this.mode === 'dark' ? 'light' : 'dark';
    if (typeof window !== 'undefined') {
      window.localStorage.setItem(STORAGE_KEY, this.mode);
    }
    this.apply();
  }

  private apply() {
    if (typeof document === 'undefined') return;
    document.documentElement.classList.toggle('dark', this.mode === 'dark');
  }
}

export const theme = new ThemeStore();
