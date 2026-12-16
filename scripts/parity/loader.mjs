// Node ESM loader hooks that let scripts import reference modules directly
// (resolves the `@/` and `open-sse/` path aliases used by 9router and stubs
// optional/heavy npm packages that the translator code paths never touch).
import { pathToFileURL } from "node:url";
import { resolve as pathResolve } from "node:path";
import { existsSync } from "node:fs";

const ROOT = process.env.NINEROUTER_REFERENCE_DIR
  ? pathResolve(process.env.NINEROUTER_REFERENCE_DIR)
  : pathResolve(process.cwd(), "_reference_9router");
const STUB_URL = pathToFileURL(pathResolve(process.cwd(), "scripts/parity/stub.mjs")).href;

function withExt(p) {
  if (existsSync(p) && !p.endsWith("/") && /\.[cm]?js$/.test(p)) return p;
  for (const ext of [".js", ".mjs", "/index.js"]) {
    if (existsSync(p + ext)) return p + ext;
  }
  return p;
}

export async function resolve(specifier, context, nextResolve) {
  if (specifier.startsWith("@/")) {
    return { url: pathToFileURL(withExt(pathResolve(ROOT, "src", specifier.slice(2)))).href, shortCircuit: true };
  }
  if (specifier.startsWith("open-sse/")) {
    return { url: pathToFileURL(withExt(pathResolve(ROOT, specifier))).href, shortCircuit: true };
  }
  try {
    return await nextResolve(specifier, context);
  } catch (err) {
    if (err?.code === "ERR_MODULE_NOT_FOUND" && !specifier.startsWith(".") && !specifier.startsWith("/") && !specifier.startsWith("file:")) {
      return { url: `${STUB_URL}?pkg=${encodeURIComponent(specifier)}`, shortCircuit: true };
    }
    throw err;
  }
}
