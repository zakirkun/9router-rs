<script>
  import { untrack } from "svelte";
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { Card, Button, Input, Toggle, ModelSelectModal } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import { AI_PROVIDERS, MEDIA_PROVIDER_KINDS } from "$lib/shared/constants/providers";

  function parseModelEntry(entry) {
    if (typeof entry !== "string") return { providerId: "", model: "" };
    const idx = entry.indexOf("/");
    if (idx < 0) return { providerId: entry, model: "" };
    return { providerId: entry.slice(0, idx), model: entry.slice(idx + 1) };
  }

  const VALID_NAME_REGEX = /^[a-zA-Z0-9_.\-]+$/;

  const KIND_LABELS = {
    webSearch: "Web Search",
    webFetch: "Web Fetch",
    image: "Text to Image",
    tts: "Text To Speech",
  };

  const EXAMPLE_PATHS = {
    webSearch: "/v1/search",
    webFetch: "/v1/web/fetch",
    image: "/v1/images/generations",
    tts: "/v1/audio/speech",
  };

  const EXAMPLE_BODIES = {
    webSearch: (n) => ({ model: n, query: "What is the latest news about AI?", search_type: "web", max_results: 5 }),
    webFetch: (n) => ({ model: n, url: "https://example.com", format: "markdown" }),
    image: (n) => ({ model: n, prompt: "A cute cat playing piano", n: 1, size: "1024x1024" }),
    tts: (n) => ({ model: n, input: "Hello, this is a test.", voice: "alloy" }),
  };

  function getListingHref(kind) {
    if (kind === "webSearch" || kind === "webFetch") return "/dashboard/media-providers/web";
    return `/dashboard/media-providers/${kind}`;
  }

  function maskB64(obj) {
    if (!obj || typeof obj !== "object") return obj;
    if (Array.isArray(obj)) return obj.map(maskB64);
    const out = {};
    for (const [k, v] of Object.entries(obj)) {
      out[k] = k === "b64_json" && typeof v === "string" && v.length > 100 ? `<${v.length} chars base64>` : maskB64(v);
    }
    return out;
  }

  let id = $derived(page.params.id);

  let combo = $state(null);
  let loading = $state(true);
  let name = $state("");
  let nameError = $state("");
  let providers = $state([]);
  let roundRobin = $state(false);
  let showPicker = $state(false);
  let logs = $state([]);
  let testing = $state(false);
  let testResult = $state(null);
  let testError = $state("");
  let apiKey = $state("");
  let connections = $state([]);
  let modelAliases = $state({});

  async function fetchAll(comboId = id) {
    try {
      const [comboRes, settingsRes, logsRes, keysRes, connsRes, aliasesRes] = await Promise.all([
        fetch(`/api/combos/${comboId}`, { cache: "no-store" }),
        fetch("/api/settings", { cache: "no-store" }),
        fetch("/api/usage/logs", { cache: "no-store" }),
        fetch("/api/keys", { cache: "no-store" }),
        fetch("/api/providers", { cache: "no-store" }),
        fetch("/api/models/alias", { cache: "no-store" }),
      ]);
      if (aliasesRes.ok) modelAliases = (await aliasesRes.json()).aliases || {};
      if (keysRes.ok) {
        const k = await keysRes.json();
        apiKey = (k.keys || []).find((x) => x.isActive !== false)?.key || "";
      }
      if (connsRes.ok) connections = ((await connsRes.json()).connections || []).filter((x) => x.isActive !== false);
      if (!comboRes.ok) {
        combo = null;
        loading = false;
        return;
      }
      const c = await comboRes.json();
      combo = c;
      name = c.name;
      providers = c.models || [];
      const s = settingsRes.ok ? await settingsRes.json() : {};
      roundRobin = s.comboStrategies?.[c.name]?.fallbackStrategy === "round-robin";
      const allLogs = logsRes.ok ? await logsRes.json() : [];
      logs = allLogs.filter((l) => typeof l === "string" && l.includes(c.name)).slice(0, 50);
    } catch {
      /* noop */
    }
    loading = false;
  }

  $effect(() => {
    const cid = id;
    untrack(() => {
      loading = true;
      fetchAll(cid);
    });
  });

  function validateName(v) {
    if (!v.trim()) {
      nameError = "Name is required";
      return false;
    }
    if (!VALID_NAME_REGEX.test(v)) {
      nameError = "Only letters, numbers, -, _ and .";
      return false;
    }
    nameError = "";
    return true;
  }

  async function saveCombo(patch) {
    const res = await fetch(`/api/combos/${id}`, {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(patch),
    });
    if (!res.ok) {
      const err = await res.json();
      alert(err.error || "Failed to save");
      return false;
    }
    return true;
  }

  async function handleSaveName() {
    if (!validateName(name)) return;
    if (name === combo.name) return;
    const ok = await saveCombo({ name });
    if (ok) await fetchAll();
  }

  async function handleAddModel(model) {
    const value = model?.value || model;
    if (!value || providers.includes(value)) return;
    const next = [...providers, value];
    providers = next;
    await saveCombo({ models: next });
  }

  async function handleDeselectModel(model) {
    const value = model?.value || model;
    if (!value || !providers.includes(value)) return;
    const next = providers.filter((p) => p !== value);
    providers = next;
    await saveCombo({ models: next });
  }

  async function handleRemoveProvider(idx) {
    const next = providers.filter((_, i) => i !== idx);
    providers = next;
    await saveCombo({ models: next });
  }

  async function handleMove(idx, dir) {
    const next = [...providers];
    const swap = idx + dir;
    if (swap < 0 || swap >= next.length) return;
    [next[idx], next[swap]] = [next[swap], next[idx]];
    providers = next;
    await saveCombo({ models: next });
  }

  async function handleToggleRoundRobin(enabled) {
    roundRobin = enabled;
    const settingsRes = await fetch("/api/settings", { cache: "no-store" });
    const s = settingsRes.ok ? await settingsRes.json() : {};
    const updated = { ...(s.comboStrategies || {}) };
    if (enabled) updated[combo.name] = { fallbackStrategy: "round-robin" };
    else delete updated[combo.name];
    await fetch("/api/settings", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ comboStrategies: updated }),
    });
  }

  async function handleDelete() {
    if (!confirm(`Delete combo "${combo.name}"?`)) return;
    const res = await fetch(`/api/combos/${id}`, { method: "DELETE" });
    if (res.ok) goto(getListingHref(combo.kind));
  }

  async function handleTest() {
    testing = true;
    testResult = null;
    testError = "";
    if (testResult?.audioUrl) {
      try {
        URL.revokeObjectURL(testResult.audioUrl);
      } catch {}
    }
    if (testResult?.imageUrl?.startsWith("blob:")) {
      try {
        URL.revokeObjectURL(testResult.imageUrl);
      } catch {}
    }
    const start = Date.now();
    try {
      const path = EXAMPLE_PATHS[combo.kind];
      const body = EXAMPLE_BODIES[combo.kind](combo.name);
      const headers = { "Content-Type": "application/json" };
      if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
      const res = await fetch(`/api${path}`, { method: "POST", headers, body: JSON.stringify(body) });
      const latencyMs = Date.now() - start;
      if (!res.ok) {
        const d = await res.json().catch(() => ({}));
        testError = d?.error?.message || d?.error || `HTTP ${res.status}`;
        testResult = { json: JSON.stringify(d, null, 2), latencyMs };
        return;
      }
      const ctype = res.headers.get("content-type") || "";
      if (ctype.startsWith("image/")) {
        const blob = await res.blob();
        testResult = { imageUrl: URL.createObjectURL(blob), latencyMs };
        return;
      }
      if (ctype.startsWith("audio/") || ctype === "application/octet-stream") {
        const blob = await res.blob();
        testResult = { audioUrl: URL.createObjectURL(blob), latencyMs };
        return;
      }
      const data = await res.json();
      const first = data?.data?.[0];
      const imageUrl = first?.b64_json ? `data:image/png;base64,${first.b64_json}` : first?.url || "";
      testResult = { json: JSON.stringify(maskB64(data), null, 2), imageUrl, latencyMs };
    } catch (e) {
      testError = e.message || "Network error";
    } finally {
      testing = false;
    }
  }

  let kindLabel = $derived(
    combo ? KIND_LABELS[combo.kind] || MEDIA_PROVIDER_KINDS.find((k) => k.id === combo.kind)?.label || "Combo" : "Combo"
  );
  let examplePath = $derived(combo ? EXAMPLE_PATHS[combo.kind] : "");
  let exampleBody = $derived(combo?.kind && EXAMPLE_BODIES[combo.kind] ? EXAMPLE_BODIES[combo.kind](combo.name) : null);
  let curlExample = $derived(
    examplePath
      ? `curl -X POST http://localhost:20128${examplePath} \\\n  -H "Content-Type: application/json" \\\n  -H "Authorization: Bearer ${apiKey || "YOUR_KEY"}" \\\n  -d '${JSON.stringify(exampleBody)}'`
      : ""
  );
  let backHref = $derived(combo ? getListingHref(combo.kind) : "/dashboard/media-providers/web");
</script>

{#if loading}
  <div class="text-text-muted text-sm">Loading...</div>
{:else if !combo}
  <div class="text-text-muted text-sm">Not found</div>
{:else}
  <div class="flex flex-col gap-6">
    <div class="flex flex-col gap-4 sm:flex-row sm:items-center sm:justify-between">
      <div class="flex items-center gap-3 min-w-0">
        <a href={backHref} class="text-text-muted hover:text-primary">
          <span class="material-symbols-outlined">arrow_back</span>
        </a>
        <div class="size-10 rounded-lg bg-brand-500/10 flex items-center justify-center">
          <span class="material-symbols-outlined text-primary">layers</span>
        </div>
        <div class="min-w-0">
          <p class="text-xs text-text-muted">{kindLabel} Combo</p>
          <code class="text-lg font-semibold font-mono">{combo.name}</code>
        </div>
      </div>
      <Button variant="outline" icon="delete" onClick={handleDelete} className="text-red-500 border-red-200 hover:bg-red-50">
        Delete
      </Button>
    </div>

    <Card>
      <h2 class="text-lg font-semibold mb-3">Settings</h2>
      <div class="flex flex-col gap-4">
        <div>
          <Input
            label="Combo Name"
            value={name}
            onChange={(e) => {
              name = e.target.value;
              validateName(e.target.value);
            }}
            onblur={handleSaveName}
            error={nameError}
          />
          <p class="text-[10px] text-text-muted mt-0.5">Only letters, numbers, -, _ and .</p>
        </div>
        <div class="flex items-center justify-between">
          <div>
            <p class="text-sm font-medium">Round Robin</p>
            <p class="text-xs text-text-muted">Rotate providers across requests instead of strict fallback order.</p>
          </div>
          <Toggle checked={roundRobin} onChange={handleToggleRoundRobin} />
        </div>
      </div>
    </Card>

    <Card>
      <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between mb-3">
        <div>
          <h2 class="text-lg font-semibold">Providers</h2>
          <p class="text-xs text-text-muted">Tried in order (top-down) or rotated when round-robin is on.</p>
        </div>
        <Button size="sm" icon="add" onClick={() => (showPicker = true)}>Add Provider</Button>
      </div>
      {#if providers.length === 0}
        <div class="text-center py-6 border border-dashed border-border rounded-lg text-text-muted text-sm">
          No providers yet.
        </div>
      {:else}
        <div class="flex flex-col gap-2">
          {#each providers as entry, idx (`${entry}-${idx}`)}
            {@const parsed = parseModelEntry(entry)}
            {@const p = AI_PROVIDERS[parsed.providerId]}
            <div class="flex items-center gap-3 p-2 rounded-lg bg-black/[0.02] dark:bg-white/[0.02]">
              <span class="text-xs text-text-muted w-5 text-center">{idx + 1}</span>
              <ProviderIcon
                src={`/providers/${parsed.providerId}.png`}
                alt={p?.name || parsed.providerId}
                size={24}
                className="object-contain rounded shrink-0"
                fallbackText={p?.textIcon || parsed.providerId.slice(0, 2).toUpperCase()}
                fallbackColor={p?.color}
              />
              <div class="min-w-0 flex-1">
                <div class="text-sm font-medium truncate">{p?.name || parsed.providerId}</div>
                {#if parsed.model}
                  <code class="text-[10px] text-text-muted font-mono truncate block">{parsed.model}</code>
                {/if}
              </div>
              <div class="flex items-center gap-0.5">
                <button
                  type="button"
                  onclick={() => handleMove(idx, -1)}
                  disabled={idx === 0}
                  class={`p-1 rounded ${idx === 0 ? "text-text-muted/20" : "text-text-muted hover:text-primary hover:bg-black/5"}`}
                  title="Move up"
                >
                  <span class="material-symbols-outlined text-[16px]">arrow_upward</span>
                </button>
                <button
                  type="button"
                  onclick={() => handleMove(idx, 1)}
                  disabled={idx === providers.length - 1}
                  class={`p-1 rounded ${idx === providers.length - 1 ? "text-text-muted/20" : "text-text-muted hover:text-primary hover:bg-black/5"}`}
                  title="Move down"
                >
                  <span class="material-symbols-outlined text-[16px]">arrow_downward</span>
                </button>
                <button
                  type="button"
                  onclick={() => handleRemoveProvider(idx)}
                  class="p-1 rounded text-text-muted hover:text-red-500 hover:bg-red-500/10"
                  title="Remove"
                >
                  <span class="material-symbols-outlined text-[16px]">close</span>
                </button>
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </Card>

    {#if combo.kind && examplePath}
      <Card>
        <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between mb-3">
          <h2 class="text-lg font-semibold">Test Example</h2>
          <Button size="sm" icon="play_arrow" onClick={handleTest} disabled={testing || providers.length === 0}>
            {testing ? "Running..." : "Run"}
          </Button>
        </div>
        <pre class="text-xs font-mono bg-black/[0.03] dark:bg-white/[0.03] p-3 rounded-lg overflow-x-auto whitespace-pre-wrap break-all">{curlExample}</pre>
        {#if testError}
          <p class="mt-3 text-xs text-red-500 break-words">{testError}</p>
        {/if}
        {#if testResult}
          <div class="mt-3 flex flex-col gap-3">
            {#if testResult.latencyMs != null}
              <span class="text-[11px] text-text-muted">⚡ {testResult.latencyMs}ms</span>
            {/if}
            {#if testResult.imageUrl}
              <div>
                <div class="flex items-center justify-end mb-1.5">
                  <a href={testResult.imageUrl} download="image.png" class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors">
                    <span class="material-symbols-outlined text-[14px]">download</span>
                    Download
                  </a>
                </div>
                <img src={testResult.imageUrl} alt="Generated" class="max-w-full rounded-lg border border-border" loading="lazy" decoding="async" />
              </div>
            {/if}
            {#if testResult.audioUrl}
              <div>
                <div class="flex items-center justify-end mb-1.5">
                  <a href={testResult.audioUrl} download="speech.mp3" class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors">
                    <span class="material-symbols-outlined text-[14px]">download</span>
                    Download
                  </a>
                </div>
                <audio controls src={testResult.audioUrl} class="w-full"></audio>
              </div>
            {/if}
            {#if testResult.json}
              <pre class="text-xs font-mono bg-black/[0.03] dark:bg-white/[0.03] p-3 rounded-lg overflow-auto max-h-[300px] whitespace-pre-wrap break-all">{testResult.json}</pre>
            {/if}
          </div>
        {/if}
      </Card>
    {/if}

    <Card>
      <h2 class="text-lg font-semibold mb-3">Usage Logs</h2>
      {#if logs.length === 0}
        <p class="text-xs text-text-muted italic">No usage yet.</p>
      {:else}
        <pre class="text-[11px] font-mono bg-black/[0.03] dark:bg-white/[0.03] p-3 rounded-lg overflow-auto max-h-[400px] whitespace-pre-wrap">{logs.join("\n")}</pre>
      {/if}
    </Card>

    {#if showPicker}
      <ModelSelectModal
        isOpen={showPicker}
        onClose={() => (showPicker = false)}
        onSelect={handleAddModel}
        onDeselect={handleDeselectModel}
        activeProviders={connections}
        {modelAliases}
        title={`Add ${kindLabel} Model`}
        kindFilter={combo.kind}
        addedModelValues={providers}
        closeOnSelect={false}
      />
    {/if}
  </div>
{/if}
