// Golden-fixture generator: runs the REFERENCE (JavaScript) translators over
// every case in tests/golden/cases/*.json and writes the reference output to
// tests/golden/expected/<name>.json. The Rust test `tests/golden.rs` replays
// the same cases through the Rust translators and compares the results.
//
// Usage (workspace root; reference checkout at ./_reference_9router or
// $NINEROUTER_REFERENCE_DIR):
//   node --no-warnings --import ./scripts/parity/register.mjs scripts/parity/gen_golden.mjs [filter]
//
// Case schema:
//   { "kind": "request",  "source", "target", "model", "provider", "stream",
//     "credentials"?: { apiKey, accessToken, providerSpecificData, rawHeaders },
//     "connectionId"?, "clientTool"?, "stripList"?, "body" }
//   { "kind": "response", "source", "target", "model"?, "provider"?, "toolNameMap"?,
//     "chunks": [ ... ], "flush"?: true }                       (flush defaults to true)
//   { "kind": "nonstream", "source", "target", "body", "customToolNames"? }
import { pathToFileURL } from "node:url";
import { readFileSync, writeFileSync, readdirSync, mkdirSync, existsSync } from "node:fs";
import { resolve, join } from "node:path";

const REF = process.env.NINEROUTER_REFERENCE_DIR
  ? resolve(process.env.NINEROUTER_REFERENCE_DIR)
  : resolve(process.cwd(), "_reference_9router");
const imp = (rel) => import(pathToFileURL(resolve(REF, rel)).href);

const translator = await imp("open-sse/translator/index.js");
const nonStream = await imp("open-sse/handlers/chatCore/nonStreamingHandler.js");

const casesDir = resolve(process.cwd(), "tests/golden/cases");
const outDir = resolve(process.cwd(), "tests/golden/expected");
mkdirSync(outDir, { recursive: true });
const filter = process.argv[2] || "";

function mapToObject(m) {
  if (!(m instanceof Map)) return m ?? null;
  return Object.fromEntries(m);
}

function jsonSafe(v) {
  return JSON.parse(JSON.stringify(v, (_k, val) => {
    if (val instanceof Map) return Object.fromEntries(val);
    if (val instanceof Set) return [...val];
    return val;
  }) ?? "null");
}

function runRequest(c) {
  const credentials = c.credentials
    ? {
        apiKey: c.credentials.apiKey,
        accessToken: c.credentials.accessToken,
        providerSpecificData: c.credentials.providerSpecificData || {},
        rawHeaders: c.credentials.rawHeaders || {},
      }
    : null;
  const body = structuredClone(c.body);
  const out = translator.translateRequest(
    c.source, c.target, c.model, body, c.stream !== false, credentials, c.provider ?? null,
    null, c.stripList || [], c.connectionId ?? null, c.clientTool ?? null,
  );
  const toolNameMap = out?._toolNameMap ? mapToObject(out._toolNameMap) : null;
  const customToolNames = out?._customToolNames ? [...out._customToolNames] : [];
  if (out) { delete out._toolNameMap; delete out._customToolNames; }
  return { body: jsonSafe(out), toolNameMap, customToolNames };
}

function runResponse(c) {
  const toolNameMap = c.toolNameMap ? new Map(Object.entries(c.toolNameMap)) : null;
  const state = {
    ...translator.initState(c.source),
    provider: c.provider ?? null,
    toolNameMap,
    customToolNames: new Set(c.customToolNames || []),
    model: c.model ?? null,
    sessionId: null,
    targetFormat: c.target,
  };
  const outputs = [];
  for (const chunk of c.chunks) {
    const r = translator.translateResponse(c.target, c.source, structuredClone(chunk), state);
    outputs.push(jsonSafe((r || []).filter((x) => x !== null && x !== undefined)));
  }
  if (c.flush !== false) {
    const r = translator.translateResponse(c.target, c.source, null, state);
    outputs.push(jsonSafe((r || []).filter((x) => x !== null && x !== undefined)));
  }
  return { outputs };
}

function runNonStream(c) {
  const out = nonStream.translateNonStreamingResponse(
    structuredClone(c.body), c.target, c.source, c.customToolNames ? new Set(c.customToolNames) : null,
  );
  return { body: jsonSafe(out) };
}

let n = 0, failed = 0;
for (const file of readdirSync(casesDir).filter((f) => f.endsWith(".json")).sort()) {
  const name = file.replace(/\.json$/, "");
  if (filter && !name.includes(filter)) continue;
  const c = JSON.parse(readFileSync(join(casesDir, file), "utf8"));
  let result;
  try {
    if (c.kind === "request") result = runRequest(c);
    else if (c.kind === "response") result = runResponse(c);
    else if (c.kind === "nonstream") result = runNonStream(c);
    else throw new Error(`unknown kind ${c.kind}`);
  } catch (e) {
    result = { error: String(e?.message || e) };
    failed++;
  }
  writeFileSync(join(outDir, file), JSON.stringify(result, null, 2) + "\n");
  n++;
}
console.log(`golden: wrote ${n} expected file(s)${failed ? `, ${failed} threw` : ""} -> ${outDir}`);
if (!existsSync(casesDir)) process.exit(1);
