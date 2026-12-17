const STORAGE_KEY = '9router_theme';

class ThemeStore {
  mode = $state<'dark' | 'light'>('light');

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

  set(next: 'dark' | 'light') {
    this.mode = next;
    if (typeof window !== 'undefined') {
      window.localStorage.setItem(STORAGE_KEY, this.mode);
    }
    this.apply();
  }

  toggle() {
    this.set(this.mode === 'dark' ? 'light' : 'dark');
  }

  private apply() {
    if (typeof document === 'undefined') return;
    document.documentElement.classList.toggle('dark', this.mode === 'dark');
    document.documentElement.style.colorScheme = this.mode;
  }
}

export const theme = new ThemeStore();
