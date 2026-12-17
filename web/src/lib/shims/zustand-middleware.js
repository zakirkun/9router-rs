// zustand/middleware `persist` + `createJSONStorage` (localStorage, same key/format:
// `{"state": {...}, "version": 0}`) so the reference theme bootstrap script keeps working.
export function createJSONStorage(getStorage) {
  let storage;
  try { storage = getStorage(); } catch { return undefined; }
  return {
    getItem: (name) => {
      const str = storage.getItem(name);
      return str ? JSON.parse(str) : null;
    },
    setItem: (name, value) => storage.setItem(name, JSON.stringify(value)),
    removeItem: (name) => storage.removeItem(name),
  };
}

export function persist(config, options) {
  return (set, get, api) => {
    const name = options?.name;
    const version = options?.version ?? 0;
    const storage = options?.storage ?? createJSONStorage(() => localStorage);
    const partialize = options?.partialize ?? ((s) => s);
    const merge = options?.merge ?? ((persisted, current) => ({ ...current, ...persisted }));
    const save = () => {
      if (!storage || !name) return;
      try { storage.setItem(name, { state: partialize(get()), version }); } catch {}
    };
    const savedSet = (...a) => { set(...a); save(); };
    api.setState = ((orig) => (...a) => { orig(...a); save(); })(api.setState);
    const initial = config(savedSet, get, api);
    let hydrated = initial;
    try {
      const stored = storage && name ? storage.getItem(name) : null;
      if (stored && stored.state) hydrated = merge(stored.state, initial);
    } catch {}
    api.persist = {
      getOptions: () => options,
      rehydrate: () => {},
      hasHydrated: () => true,
      onHydrate: () => () => {},
      onFinishHydration: (cb) => { cb(get()); return () => {}; },
      clearStorage: () => storage?.removeItem(name),
    };
    options?.onRehydrateStorage?.(hydrated)?.(hydrated, undefined);
    return hydrated;
  };
}
