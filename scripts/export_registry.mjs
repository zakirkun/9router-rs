// Export the reference 9router provider registry to a static JSON snapshot that
// the Rust binary embeds at compile time (assets/registry.json).
//
// Usage (from the workspace root, with ./_reference_9router present):
//   node --no-warnings --import ./scripts/parity/register.mjs scripts/export_registry.mjs
//
// The snapshot contains the *computed* runtime tables exactly as the JS gateway
// builds them (open-sse/providers/index.js): PROVIDERS (transport per provider,
// format default + oauth-injected fields), PROVIDER_MODELS (normalized model
// lists keyed by alias), PROVIDER_OAUTH, plus the raw registry entries (ids,
// aliases, display, noAuth flags). Functions are dropped.
import { pathToFileURL } from "node:url";
import { writeFileSync, mkdirSync } from "node:fs";
import { resolve, dirname } from "node:path";

const root = resolve(process.cwd(), "_reference_9router");
const imp = (rel) => import(pathToFileURL(resolve(root, rel)).href);

const { default: REGISTRY } = await imp("open-sse/providers/registry/index.js");
const { PROVIDERS, PROVIDER_MODELS, PROVIDER_OAUTH } = await imp("open-sse/providers/index.js");
let freeProviders = {};
try {
  const shared = await imp("src/shared/constants/providers.js");
  freeProviders = shared.FREE_PROVIDERS || {};
} catch (e) {
  console.warn("FREE_PROVIDERS unavailable:", e.message);
}

const SECRET_KEYS = new Set(["clientSecret", "client_secret"]);
const SECRET_VALUE_RE = /(?:GOCSPX-[0-9A-Za-z_-]+|\.apps\.googleusercontent\.com$)/;

function clean(value, key = "") {
  if (typeof value === "function") return undefined;
  if (value instanceof RegExp) return value.source;
  if (typeof value === "string") {
    if (SECRET_KEYS.has(key) || SECRET_VALUE_RE.test(value)) return undefined;
    return value;
  }
  if (Array.isArray(value)) return value.map((v) => clean(v)).filter((v) => v !== undefined);
  if (value && typeof value === "object") {
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      if (SECRET_KEYS.has(k)) continue;
      const c = clean(v, k);
      if (c !== undefined) out[k] = c;
    }
    return out;
  }
  return value;
}

const registry = REGISTRY.map((e) => {
  const { models, transport, transports, oauth, ...rest } = e;
  return clean(rest);
});

const snapshot = {
  registry,
  providers: clean(PROVIDERS),
  providerModels: clean(PROVIDER_MODELS),
  providerOauth: clean(PROVIDER_OAUTH),
  noAuthProviders: Object.entries(freeProviders).filter(([, v]) => v?.noAuth).map(([k]) => k),
};

const out = resolve(process.cwd(), "assets/registry.json");
mkdirSync(dirname(out), { recursive: true });
writeFileSync(out, JSON.stringify(snapshot));
console.log(`exported ${registry.length} registry entries, ${Object.keys(snapshot.providers).length} transports, ${Object.keys(snapshot.providerModels).length} model tables -> ${out}`);

// Also export model pricing tables (zero secrets, pure $/1M token rates)
const pricingMod = await imp("open-sse/providers/pricing.js");
const pricingSnapshot = {
  freeModelNamespaces: clean(pricingMod.FREE_MODEL_NAMESPACES || []),
  modelPricing: clean(pricingMod.MODEL_PRICING || {}),
  providerPricing: clean(pricingMod.PROVIDER_PRICING || {}),
  patternPricing: clean(pricingMod.PATTERN_PRICING || []),
};
const pricingOut = resolve(process.cwd(), "assets/pricing.json");
writeFileSync(pricingOut, JSON.stringify(pricingSnapshot));
console.log(`exported ${Object.keys(pricingSnapshot.modelPricing).length} model prices, ${Object.keys(pricingSnapshot.providerPricing).length} provider price tables, ${pricingSnapshot.patternPricing.length} patterns -> ${pricingOut}`);
