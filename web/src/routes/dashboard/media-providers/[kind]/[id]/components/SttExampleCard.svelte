<script>
  import { untrack } from "svelte";
  import { Card } from "$lib/shared/components";
  import { getProviderAlias } from "$lib/shared/constants/providers";
  import { getModelKind, getModelsByProviderId } from "$lib/shared/constants/models";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import Row from "./ExampleRow.svelte";

  let { providerId } = $props();

  let providerAlias = $derived(getProviderAlias(providerId));
  let builtinSttModels = $derived(
    getModelsByProviderId(providerId).filter((m) => getModelKind(m) === "stt")
  );
  let customSttModels = $state([]);
  let sttModels = $derived([...builtinSttModels, ...customSttModels]);

  let selectedModel = $state("");
  let audioFile = $state(null);
  let language = $state("");
  let prompt = $state("");
  let responseFormat = $state("json");
  let temperature = $state("");
  let granularity = $state("");
  let tagAudioEvents = $state(false);
  let diarize = $state(false);
  let numSpeakers = $state("");
  let apiKey = $state("");
  let useTunnel = $state(false);
  let localEndpoint = $state("");
  let tunnelEndpoint = $state("");
  let result = $state(null);
  let latency = $state(null);
  let running = $state(false);
  let error = $state("");

  const clipCurl = useCopyToClipboard();
  const clipRes = useCopyToClipboard();

  $effect(() => {
    const first = builtinSttModels[0]?.id ?? "";
    untrack(() => {
      if (!selectedModel && first) selectedModel = first;
    });
  });

  $effect(() => {
    const alias = providerAlias;
    let cancelled = false;
    untrack(() => {
      localEndpoint = window.location.origin;
      fetch("/api/keys")
        .then((r) => r.json())
        .then((d) => {
          if (!cancelled) apiKey = (d.keys || []).find((k) => k.isActive !== false)?.key || "";
        })
        .catch(() => {});
      fetch("/api/tunnel/status")
        .then((r) => r.json())
        .then((d) => {
          if (!cancelled && d.publicUrl) tunnelEndpoint = d.publicUrl;
        })
        .catch(() => {});
    });
    const loadCustom = () => {
      fetch("/api/models/custom", { cache: "no-store" })
        .then((r) => r.json())
        .then((d) => {
          if (cancelled) return;
          customSttModels = (d.models || []).filter(
            (m) => getModelKind(m) === "stt" && m.providerAlias === alias
          );
        })
        .catch(() => {});
    };
    loadCustom();
    window.addEventListener("focus", loadCustom);
    window.addEventListener("customModelChanged", loadCustom);
    return () => {
      cancelled = true;
      window.removeEventListener("focus", loadCustom);
      window.removeEventListener("customModelChanged", loadCustom);
    };
  });

  let selectedModelObj = $derived(sttModels.find((m) => m.id === selectedModel));
  let allowedParams = $derived(Array.isArray(selectedModelObj?.params) ? selectedModelObj.params : []);
  let responseFormats = $derived(
    selectedModelObj?.responseFormats || ["json", "text", "srt", "verbose_json", "vtt"]
  );
  let endpoint = $derived(useTunnel ? tunnelEndpoint : localEndpoint);
  let modelFull = $derived(selectedModel ? `${providerAlias}/${selectedModel}` : "");

  let curlSnippet = $derived(
    `curl -X POST ${endpoint}/v1/audio/transcriptions \\\n  -H "Authorization: Bearer ${apiKey || "YOUR_KEY"}" \\\n  -F "file=@${audioFile?.name || "audio.mp3"}" \\\n  -F "model=${modelFull}"${allowedParams.includes("language") && language ? ` \\\n  -F "language=${language}"` : ""}${allowedParams.includes("response_format") ? ` \\\n  -F "response_format=${responseFormat}"` : ""}${allowedParams.includes("temperature") && temperature ? ` \\\n  -F "temperature=${temperature}"` : ""}${allowedParams.includes("prompt") && prompt ? ` \\\n  -F "prompt=${prompt}"` : ""}${allowedParams.includes("timestamps_granularity") && granularity ? ` \\\n  -F "timestamps_granularity=${granularity}"` : ""}${allowedParams.includes("tag_audio_events") && tagAudioEvents ? ` \\\n  -F "tag_audio_events=true"` : ""}${allowedParams.includes("diarize") && diarize ? ` \\\n  -F "diarize=true"` : ""}${allowedParams.includes("num_speakers") && !diarize && numSpeakers ? ` \\\n  -F "num_speakers=${numSpeakers}"` : ""}`
  );

  async function handleRun() {
    if (!audioFile || !modelFull) return;
    running = true;
    error = "";
    result = null;
    const start = Date.now();
    try {
      const fd = new FormData();
      fd.append("file", audioFile);
      fd.append("model", modelFull);
      if (allowedParams.includes("language") && language) fd.append("language", language);
      if (allowedParams.includes("response_format")) fd.append("response_format", responseFormat);
      if (allowedParams.includes("temperature") && temperature) fd.append("temperature", temperature);
      if (allowedParams.includes("prompt") && prompt) fd.append("prompt", prompt);
      if (allowedParams.includes("timestamps_granularity") && granularity) {
        fd.append("timestamps_granularity", granularity);
      }
      if (allowedParams.includes("tag_audio_events") && tagAudioEvents) {
        fd.append("tag_audio_events", "true");
      }
      if (allowedParams.includes("diarize") && diarize) {
        fd.append("diarize", "true");
      } else if (allowedParams.includes("num_speakers") && numSpeakers) {
        fd.append("num_speakers", numSpeakers);
      }

      const headers = {};
      if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
      const res = await fetch("/api/v1/audio/transcriptions", { method: "POST", headers, body: fd });
      latency = Date.now() - start;
      const ct = res.headers.get("content-type") || "";
      const data = ct.includes("application/json") ? await res.json() : await res.text();
      if (!res.ok) {
        error = data?.error?.message || data?.error || data || `HTTP ${res.status}`;
        return;
      }
      result = data;
    } catch (e) {
      error = e.message || "Network error";
    } finally {
      running = false;
    }
  }

  let resultStr = $derived(
    typeof result === "string"
      ? result
      : result
        ? JSON.stringify(result, null, 2)
        : `{\n  "text": "Hello world..."\n}`
  );
</script>

<Card>
  <h2 class="text-lg font-semibold mb-4">Example</h2>
  <div class="flex flex-col gap-2.5">
    {#if sttModels.length > 0}
      <Row label="Model">
        <select
          value={selectedModel}
          onchange={(e) => (selectedModel = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each sttModels as m (m.id)}
            <option value={m.id}>{m.name || m.id}</option>
          {/each}
        </select>
      </Row>
    {:else}
      <Row label="Model">
        <input
          value={selectedModel}
          oninput={(e) => (selectedModel = e.currentTarget.value)}
          placeholder="Enter model id"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
        />
      </Row>
    {/if}

    <Row label="Endpoint">
      <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
        <span class="w-full min-w-0 flex-1 px-3 py-1.5 text-sm font-mono text-text-main bg-sidebar rounded-lg truncate">
          {endpoint}/v1/audio/transcriptions
        </span>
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
      <span class="px-3 py-1.5 text-sm font-mono text-text-main bg-sidebar rounded-lg truncate block">
        {#if apiKey}
          {`${apiKey.slice(0, 8)}${"\u2022".repeat(Math.min(20, Math.max(0, apiKey.length - 8)))}`}
        {:else}
          <span class="text-text-muted italic">No key configured</span>
        {/if}
      </span>
    </Row>

    <Row label="Audio File">
      <div class="flex flex-col gap-2">
        <input
          type="file"
          accept="audio/*,video/mp4,.m4a,.mp3,.wav,.ogg,.flac,.webm,.opus"
          onchange={(e) => (audioFile = e.currentTarget.files?.[0] || null)}
          class="w-full text-xs text-text-muted file:mr-2 file:py-1 file:px-2.5 file:rounded-lg file:border file:border-border file:bg-background file:text-text-main hover:file:bg-sidebar file:cursor-pointer"
        />
        {#if audioFile}
          <span class="text-xs text-text-muted font-mono">
            {audioFile.name} · {(audioFile.size / 1024).toFixed(1)} KB
          </span>
        {/if}
      </div>
    </Row>

    {#if allowedParams.includes("language")}
      <Row label="Language">
        <input
          value={language}
          oninput={(e) => (language = e.currentTarget.value)}
          placeholder="e.g. en, vi, ja (auto-detect if empty)"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
        />
      </Row>
    {/if}

    {#if allowedParams.includes("prompt")}
      <Row label="Prompt">
        <input
          value={prompt}
          oninput={(e) => (prompt = e.currentTarget.value)}
          placeholder="optional context to improve accuracy"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        />
      </Row>
    {/if}

    {#if allowedParams.includes("temperature")}
      <Row label="Temperature">
        <input
          type="number"
          step="0.1"
          min="0"
          max="1"
          value={temperature}
          oninput={(e) => (temperature = e.currentTarget.value)}
          placeholder="0 - 1 (default 0)"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        />
      </Row>
    {/if}

    {#if allowedParams.includes("response_format")}
      <Row label="Response Format">
        <select
          value={responseFormat}
          onchange={(e) => (responseFormat = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each responseFormats as format (format)}
            <option value={format}>{format}</option>
          {/each}
        </select>
      </Row>
    {/if}

    {#if allowedParams.includes("timestamps_granularity")}
      <Row label="Timestamps">
        <select
          value={granularity}
          onchange={(e) => (granularity = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          <option value="">provider default</option>
          <option value="word">word</option>
          <option value="character">character</option>
          <option value="none">none</option>
        </select>
      </Row>
    {/if}

    {#if allowedParams.includes("tag_audio_events")}
      <Row label="Tag audio events">
        <label class="flex items-center gap-2 text-sm text-text-muted">
          <input
            type="checkbox"
            checked={tagAudioEvents}
            onchange={(e) => (tagAudioEvents = e.currentTarget.checked)}
            class="accent-primary"
          />
          Label non-speech sounds as [laughter], [applause], ...
        </label>
      </Row>
    {/if}

    {#if allowedParams.includes("diarize")}
      <Row label="Speaker labels">
        <label class="flex items-center gap-2 text-sm text-text-muted">
          <input
            type="checkbox"
            checked={diarize}
            onchange={(e) => (diarize = e.currentTarget.checked)}
            class="accent-primary"
          />
          Detect speakers automatically (overrides speaker count)
        </label>
      </Row>
    {/if}

    {#if allowedParams.includes("num_speakers")}
      <Row label="Speaker count">
        <input
          type="number"
          step="1"
          min="1"
          max="32"
          value={numSpeakers}
          oninput={(e) => (numSpeakers = e.currentTarget.value)}
          disabled={diarize}
          placeholder="auto-detect"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary disabled:opacity-50"
        />
      </Row>
    {/if}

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
            disabled={running || !audioFile || !modelFull}
            class="flex w-full sm:w-auto items-center justify-center gap-1.5 px-3 py-1 rounded-lg bg-[#e56a4a] text-white text-xs font-medium hover:bg-[#c24a2f] transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            <span class="material-symbols-outlined text-[14px]" style={running ? "animation: spin 1s linear infinite;" : undefined}>
              play_arrow
            </span>
            {running ? "Transcribing..." : "Run"}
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
          Response {#if result && latency}<span class="font-normal normal-case">&#9889; {latency}ms</span>{/if}
        </span>
        {#if result}
          <button
            type="button"
            onclick={() => clipRes.copy(resultStr)}
            class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
          >
            <span class="material-symbols-outlined text-[14px]">{clipRes.copied ? "check" : "content_copy"}</span>
            {clipRes.copied ? "Copied" : "Copy"}
          </button>
        {/if}
      </div>
      <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all opacity-70">{resultStr}</pre>
    </div>
  </div>
</Card>
