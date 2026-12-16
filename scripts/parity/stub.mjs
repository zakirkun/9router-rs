// Generic stub for npm packages that are not installed in the parity harness.
// Every named import resolves to a no-op function; the translator / routing
// code paths exercised by the parity fixtures never call into these packages.
const noop = () => undefined;
const handler = {
  get(_t, prop) {
    if (prop === "__esModule") return true;
    if (prop === "then") return undefined;
    return new Proxy(noop, handler);
  },
  apply() { return undefined; },
  construct() { return new Proxy({}, handler); },
};
const stub = new Proxy(noop, handler);
export default stub;
export const v4 = () => "00000000-0000-4000-8000-000000000000";
export const machineIdSync = () => "parity-machine-id";
export const fetch = globalThis.fetch;
export const Agent = class {};
export const ProxyAgent = class {};
export const setGlobalDispatcher = noop;
export const getGlobalDispatcher = noop;
export const SocksProxyAgent = class {};
export const SignJWT = class {};
export const jwtVerify = noop;
export const compare = noop;
export const hash = noop;
