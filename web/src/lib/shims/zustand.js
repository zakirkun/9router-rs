// Minimal zustand-compatible store for Svelte (reference stores are copied verbatim).
// `create(init)` returns a function usable like the React hook (`useStore(selector)` returns
// the selected value snapshot) that ALSO satisfies the Svelte store contract, so components
// can write `$useStore.field` reactively and `useStore.getState().action()` imperatively.
function createStoreImpl(createState) {
  let state;
  const listeners = new Set();
  const setState = (partial, replace) => {
    const next = typeof partial === "function" ? partial(state) : partial;
    if (Object.is(next, state)) return;
    const previous = state;
    state = replace ?? (typeof next !== "object" || next === null) ? next : Object.assign({}, state, next);
    listeners.forEach((l) => l(state, previous));
  };
  const getState = () => state;
  const getInitialState = () => initialState;
  const subscribeRaw = (listener) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  const api = { setState, getState, getInitialState, subscribe: subscribeRaw };
  const initialState = (state = createState(setState, getState, api));
  return api;
}

export function create(createState) {
  if (!createState) return create;
  const api = createStoreImpl(createState);
  const useBoundStore = (selector) => (selector ? selector(api.getState()) : api.getState());
  useBoundStore.getState = api.getState;
  useBoundStore.setState = api.setState;
  useBoundStore.getInitialState = api.getInitialState;
  // Svelte store contract: call run immediately, then on every change.
  useBoundStore.subscribe = (run) => {
    run(api.getState());
    return api.subscribe((s) => run(s));
  };
  useBoundStore.subscribeRaw = api.subscribe;
  useBoundStore.persist = api.persist;
  return useBoundStore;
}

export const createStore = (createState) => createStoreImpl(createState);
export default create;
