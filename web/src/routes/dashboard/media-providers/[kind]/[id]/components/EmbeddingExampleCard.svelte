<script>
  import { untrack } from "svelte";
  import { Card } from "$lib/shared/components";
  import { getProviderAlias, isCustomEmbeddingProvider } from "$lib/shared/constants/providers";
  import { getModelsByProviderId, getModelKind } from "$lib/shared/constants/models";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { INPUT_TYPE_VALUES, DEFAULT_INPUT_TYPE } from "open-sse/config/embeddingParams.js";
  import Row from "./ExampleRow.svelte";

  const DEFAULT_RESPONSE_EXAMPLE = `{
  "object": "list",
  "data": [{
    "object": "embedding",
    "index": 0,
    "embedding": [0.002301, -0.019212, 0.004815, -0.031249, ...]
  }],
  "model": "...",
  "usage": { "prompt_tokens": 9, "total_tokens": 9 }
}`;

  let { providerId, customAlias = "" } = $props();

  let isCustom = $derived(isCustomEmbeddingProvider(providerId));
  let providerAlias = $derived(isCustom ? customAlias || providerId : getProviderAlias(providerId));
  let embeddingModels = $derived(
    isCustom ? [] : getModelsByProviderId(providerId).filter((m) => getModelKind(m) === "embedding")
  );

  let selectedModel = $state("");
  let input = $state("The quick brown fox jumps over the lazy dog");
  let dimensions = $state("");
  let inputType = $state(DEFAULT_INPUT_TYPE);
  let apiKey = $state("");
  let useTunnel = $state(false);
  let localEndpoint = $state("");
  let tunnelEndpoint = $state("");
  let result = $state(null);
  let running = $state(false);
  let error = $state("");

  const clipCurl = useCopyToClipboard();
  const clipRes = useCopyToClipboard();

  $effect(() => {
    const first = embeddingModels[0]?.id ?? "";
    untrack(() => {
      if (!selectedModel && first) selectedModel = first;
    });
  });

  $effect(() => {
    untrack(() => {
      localEndpoint = window.location.origin;
      fetch("/api/keys")
        .then((r) => r.json())
        .then((d) => {
          apiKey = (d.keys || []).find((k) => k.isActive !== false)?.key || "";
        })
        .catch(() => {});
      fetch("/api/tunnel/status")
        .then((r) => r.json())
        .then((d) => {
          if (d.publicUrl) tunnelEndpoint = d.publicUrl;
        })
        .catch(() => {});
    });
  });

  let selectedModelObj = $derived(embeddingModels.find((m) => m.id === selectedModel));
  let allowedParams = $derived(Array.isArray(selectedModelObj?.params) ? selectedModelObj.params : []);
  let endpoint = $derived(useTunnel ? tunnelEndpoint : localEndpoint);
  let modelFull = $derived(selectedModel ? `${providerAlias}/${selectedModel}` : "");

  function buildBody() {
    const body = { model: modelFull, input: input.trim() };
    const dim = Number(dimensions);
    if (dimensions && Number.isFinite(dim) && dim > 0) body.dimensions = dim;
    if (allowedParams.includes("input_type")) body.input_type = inputType;
    return body;
  }

  let curlSnippet = $derived(
    `curl -X POST ${endpoint}/v1/embeddings \\\n  -H "Content-Type: application/json" \\\n  -H "Authorization: Bearer ${apiKey || "YOUR_KEY"}" \\\n  -d '${JSON.stringify(buildBody())}'`
  );

  async function handleRun() {
    if (!input.trim() || !modelFull) return;
    running = true;
    error = "";
    result = null;
    const start = Date.now();
    try {
      const headers = { "Content-Type": "application/json" };
      if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
      const res = await fetch("/api/v1/embeddings", {
        method: "POST",
        headers,
        body: JSON.stringify(buildBody()),
      });
      const latencyMs = Date.now() - start;
      const data = await res.json();
      if (!res.ok) {
        error = data?.error?.message || data?.error || `HTTP ${res.status}`;
        return;
      }
      result = { data, latencyMs };
    } catch (e) {
      error = e.message || "Network error";
    } finally {
      running = false;
    }
  }

  function formatResultJson(data) {
    if (!data) return DEFAULT_RESPONSE_EXAMPLE;
    const clone = JSON.parse(JSON.stringify(data));
    (clone.data || []).forEach((item) => {
      if (Array.isArray(item.embedding) && item.embedding.length > 4) {
        item.embedding = [
          ...item.embedding.slice(0, 4).map((v) => parseFloat(v.toFixed(6))),
          `... (${item.embedding.length} dims)`,
        ];
      }
    });
    return JSON.stringify(clone, null, 2);
  }

  let resultJson = $derived(result ? JSON.stringify(result.data, null, 2) : "");
</script>

<Card>
  <h2 class="text-lg font-semibold mb-4">Example</h2>

  <div class="flex flex-col gap-2.5">
    <Row label="Model">
      {#if isCustom}
        <input
          value={selectedModel}
          oninput={(e) => (selectedModel = e.currentTarget.value)}
          placeholder="e.g. voyage-3, embed-english-v3.0, text-embedding-3-small"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
        />
      {:else}
        <select
          value={selectedModel}
          onchange={(e) => (selectedModel = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each embeddingModels as m (m.id)}
            <option value={m.id}>{m.name || m.id}</option>
          {/each}
        </select>
      {/if}
    </Row>

    <Row label="Endpoint">
      <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
        <input
          value={endpoint}
          oninput={(e) => (useTunnel ? (tunnelEndpoint = e.currentTarget.value) : (localEndpoint = e.currentTarget.value))}
          class="w-full min-w-0 flex-1 px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
          placeholder="http://localhost:3000"
        />
        {#if tunnelEndpoint}
          <button
            type="button"
            onclick={() => (useTunnel = !useTunnel)}
            title={useTunnel ? "Using tunnel" : "Using local"}
            class={`flex items-center gap-1 text-xs px-2 py-1.5 rounded-lg border shrink-0 transition-colors ${
              useTunnel ? "border-brand-500/40 bg-brand-500/10 text-primary" : "border-border text-text-muted hover:text-primary"
            }`}
          >
            <span class="material-symbols-outlined text-[14px]">wifi_tethering</span>
            Tunnel
          </button>
        {/if}
      </div>
    </Row>

    <Row label="API Key">
      <input
        type="password"
        value={apiKey}
        oninput={(e) => (apiKey = e.currentTarget.value)}
        placeholder="sk-..."
        class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
      />
    </Row>

    <Row label="Input">
      <div class="relative">
        <input
          value={input}
          oninput={(e) => (input = e.currentTarget.value)}
          class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        />
        {#if input}
          <button
            type="button"
            onclick={() => (input = "")}
            class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
          >
            <span class="material-symbols-outlined text-[14px]">close</span>
          </button>
        {/if}
      </div>
    </Row>

    {#if allowedParams.includes("input_type")}
      <Row label="Input Type">
        <select
          value={inputType}
          onchange={(e) => (inputType = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each INPUT_TYPE_VALUES as v (v)}
            <option value={v}>{v}</option>
          {/each}
        </select>
      </Row>
    {/if}

    <Row label="Dimensions">
      <input
        type="number"
        min="1"
        value={dimensions}
        oninput={(e) => (dimensions = e.currentTarget.value)}
        placeholder="optional, e.g. 512, 1024 (leave empty for default)"
        class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
      />
    </Row>

    <div class="mt-1">
      <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between mb-1.5">
        <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">Request</span>
        <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
          <button
            type="button"
            onclick={() => clipCurl.copy(curlSnippet)}
            class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
          >
            <span class="material-symbols-outlined text-[14px]">{clipCurl.copied ? "check" : "content_copy"}</span>
            {clipCurl.copied ? "Copied" : "Copy"}
          </button>
          <button
            type="button"
            onclick={handleRun}
            disabled={running || !input.trim() || !modelFull}
            class="flex w-full sm:w-auto items-center justify-center gap-1.5 px-3 py-1 rounded-lg bg-[#e56a4a] text-white text-xs font-medium hover:bg-[#c24a2f] transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            <span class="material-symbols-outlined text-[14px]" style={running ? "animation: spin 1s linear infinite;" : undefined}>
              play_arrow
            </span>
            {running ? "Running..." : "Run"}
          </button>
        </div>
      </div>
      <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all">{curlSnippet}</pre>
    </div>

    {#if error}
      <p class="text-xs text-red-500 break-words">{error}</p>
    {/if}

    <div>
      <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between mb-1.5">
        <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">
          Response {#if result}<span class="font-normal normal-case">&#9889; {result.latencyMs}ms</span>{/if}
        </span>
        {#if result}
          <button
            type="button"
            onclick={() => clipRes.copy(resultJson)}
            class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
          >
            <span class="material-symbols-outlined text-[14px]">{clipRes.copied ? "check" : "content_copy"}</span>
            {clipRes.copied ? "Copied" : "Copy"}
          </button>
        {/if}
      </div>
      <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all opacity-70">{formatResultJson(result?.data)}</pre>
    </div>
  </div>
</Card>
