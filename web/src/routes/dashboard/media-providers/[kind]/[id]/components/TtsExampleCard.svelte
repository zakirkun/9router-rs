<script>
  import { untrack } from "svelte";
  import { Card, Modal } from "$lib/shared/components";
  import { AI_PROVIDERS, getProviderAlias } from "$lib/shared/constants/providers";
  import { getModelsByProviderId, getModelKind } from "$lib/shared/constants/models";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { TTS_PROVIDER_CONFIG } from "$lib/shared/constants/ttsProviders";
  import { translate } from "$lib/i18n/runtime";
  import { getTtsVoicesForModel } from "open-sse/config/ttsModels.js";
  import { GOOGLE_TTS_LANGUAGES } from "open-sse/config/googleTtsLanguages.js";
  import Row from "./ExampleRow.svelte";

  const DEFAULT_TTS_RESPONSE_EXAMPLE = `// Audio will appear here after running.
// Example JSON response (response_format=json):
{
  "format": "mp3",
  "audio": "//NExAANaAIIAUAAANNNNNNNN..." // base64 encoded MP3
}`;

  function pcmToWavBlob(pcmArrayBuffer, sampleRate = 24000, numChannels = 1) {
    const bytesPerSample = 2;
    const blockAlign = numChannels * bytesPerSample;
    const byteRate = sampleRate * blockAlign;
    const dataSize = pcmArrayBuffer.byteLength;
    const buffer = new ArrayBuffer(44 + dataSize);
    const view = new DataView(buffer);

    function writeString(offset, string) {
      for (let i = 0; i < string.length; i++) {
        view.setUint8(offset + i, string.charCodeAt(i));
      }
    }

    writeString(0, "RIFF");
    view.setUint32(4, 36 + dataSize, true);
    writeString(8, "WAVE");
    writeString(12, "fmt ");
    view.setUint32(16, 16, true);
    view.setUint16(20, 1, true);
    view.setUint16(22, numChannels, true);
    view.setUint32(24, sampleRate, true);
    view.setUint32(28, byteRate, true);
    view.setUint16(32, blockAlign, true);
    view.setUint16(34, 16, true);
    writeString(36, "data");
    view.setUint32(40, dataSize, true);

    new Uint8Array(buffer, 44).set(new Uint8Array(pcmArrayBuffer));
    return new Blob([buffer], { type: "audio/wav" });
  }

  let { providerId } = $props();

  let providerAlias = $derived(getProviderAlias(providerId));
  let config = $derived(TTS_PROVIDER_CONFIG[providerId] || TTS_PROVIDER_CONFIG["edge-tts"]);
  let formatOptions = $derived(
    config.formatOptions || [
      { value: "mp3", label: "MP3 (Binary)" },
      { value: "json", label: "JSON (Base64)" },
    ]
  );

  let selectedVoice = $state("");
  let selectedVoiceName = $state("");
  let voiceId = $state("");
  let countryVoices = $state([]);
  let selectedLang = $state("");
  let selectedModel = $state("");
  let liveModels = $state(null);

  let input = $state("Hello, this is a text to speech test.");
  let style = $state("");
  let apiKey = $state("");
  let useTunnel = $state(false);
  let localEndpoint = $state("");
  let tunnelEndpoint = $state("");
  let responseFormat = $state("mp3");
  let audioUrl = $state("");
  let downloadUrl = $state("");
  let jsonResponse = $state(null);
  let running = $state(false);
  let error = $state("");
  let latency = $state(null);

  let modalOpen = $state(false);
  let languages = $state([]);
  let modalLoading = $state(false);
  let modalSearch = $state("");
  let modalError = $state("");
  let byLang = $state({});
  let languageHint = $state("");
  let connectionCount = $state(0);

  const clipCurl = useCopyToClipboard();

  function autofocus(node) {
    node.focus();
  }

  $effect(() => {
    const pid = providerId;
    const ep = config.modelsEndpoint;
    if (!ep) {
      liveModels = null;
      return;
    }
    let cancelled = false;
    fetch(ep)
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (!cancelled && d?.source === "live" && d.models?.length) liveModels = d.models;
      })
      .catch(() => {});
    void pid;
    return () => {
      cancelled = true;
    };
  });

  $effect(() => {
    const pid = providerId;
    const cfg = config;
    untrack(() => {
      localEndpoint = window.location.origin;
      fetch("/api/keys")
        .then((r) => r.json())
        .then((d) => {
          apiKey = (d.keys || []).find((k) => k.isActive !== false)?.key || "";
        })
        .catch(() => {});
      fetch("/api/providers", { cache: "no-store" })
        .then((r) => r.json())
        .then((d) => {
          connectionCount = (d.connections || []).filter((c) => c.provider === pid && c.isActive !== false).length;
        })
        .catch(() => {});
      fetch("/api/tunnel/status")
        .then((r) => r.json())
        .then((d) => {
          if (d.publicUrl) tunnelEndpoint = d.publicUrl;
        })
        .catch(() => {});

      const initialModel = (() => {
        const cfgModels = AI_PROVIDERS[pid]?.ttsConfig?.models;
        if (cfgModels?.length) return cfgModels[0].id;
        if (cfg.hasModelSelector && cfg.modelKey) {
          const models = getModelsByProviderId(cfg.modelKey);
          return models?.[0]?.id || "";
        }
        return "";
      })();
      selectedModel = initialModel;
      voiceId = cfg.defaultVoiceId || "";
      selectedVoice = cfg.defaultVoiceId || "";
      selectedVoiceName = "";
      countryVoices = [];
      selectedLang = "";
      languages = [];
      byLang = {};
      responseFormat = cfg.defaultFormat || cfg.formatOptions?.[0]?.value || "mp3";
      audioUrl = "";
      downloadUrl = "";

      if (cfg.voiceSource === "hardcoded") {
        const defaultModel = initialModel;
        const voices =
          cfg.voicesPerModel && defaultModel
            ? getTtsVoicesForModel(pid, defaultModel) || []
            : getModelsByProviderId(cfg.voiceKey || pid).filter((m) => getModelKind(m) === "tts");
        if (voices.length) {
          if (cfg.hasBrowseButton) {
            const defaultVoice = voices.find((v) => v.id === "en") || voices[0];
            selectedLang = defaultVoice.id;
            selectedVoice = defaultVoice.id;
            selectedVoiceName = defaultVoice.name;
            countryVoices = [{ id: defaultVoice.id, name: defaultVoice.name }];
          } else {
            countryVoices = voices;
            selectedVoice = voices[0].id;
            selectedVoiceName = voices[0].name || voices[0].id;
            if (cfg.hasVoiceIdInput) voiceId = voices[0].id;
          }
        }
      }
    });
  });

  $effect(() => {
    const model = selectedModel;
    const pid = providerId;
    const perModel = config.voicesPerModel;
    if (!perModel || !model) return;
    untrack(() => {
      const voices = getTtsVoicesForModel(pid, model) || [];
      countryVoices = voices;
      if (voices.length) {
        selectedVoice = voices[0].id;
        selectedVoiceName = voices[0].name || voices[0].id;
      } else {
        selectedVoice = "";
        selectedVoiceName = "";
      }
    });
  });

  async function openModal() {
    modalOpen = true;
    modalSearch = "";
    modalError = "";
    if (languages.length) return;
    modalLoading = true;
    try {
      if (config.voiceSource === "hardcoded") {
        const voiceKey = config.voiceKey || providerId;
        const voices = getModelsByProviderId(voiceKey).filter((m) => getModelKind(m) === "tts");
        const byLangMap = {};
        for (const v of voices) {
          if (!byLangMap[v.id]) byLangMap[v.id] = { code: v.id, name: v.name, voices: [{ id: v.id, name: v.name }] };
        }
        byLang = byLangMap;
        languages = Object.values(byLangMap).sort((a, b) => a.name.localeCompare(b.name));
      } else {
        const url = config.apiEndpoint
          ? config.apiEndpoint
          : `/api/media-providers/tts/voices?provider=${providerId === "local-device" ? "local-device" : "edge-tts"}`;
        const r = await fetch(url);
        const d = await r.json();
        if (d.error) {
          modalError = d.error;
          return;
        }
        languages = d.languages || [];
        byLang = d.byLang || {};
      }
    } catch (e) {
      modalError = e.message;
    } finally {
      modalLoading = false;
    }
  }

  function handlePickLanguage(lang) {
    modalOpen = false;
    selectedLang = lang.code;
    const voices = byLang[lang.code]?.voices || [];
    countryVoices = voices;
    if (voices.length) {
      selectedVoice = voices[0].id;
      selectedVoiceName = voices[0].name;
      if (config.hasVoiceIdInput) voiceId = voices[0].id;
    }
  }

  let filteredLanguages = $derived(
    modalSearch
      ? languages.filter(
          (c) =>
            c.name.toLowerCase().includes(modalSearch.toLowerCase()) ||
            c.code.toLowerCase().includes(modalSearch.toLowerCase())
        )
      : languages
  );

  let endpoint = $derived(useTunnel ? tunnelEndpoint : localEndpoint);
  let activeVoiceId = $derived(config.hasVoiceIdInput ? voiceId || selectedVoice : selectedVoice);
  let modelFull = $derived.by(() => {
    if (providerId === "selfhosted-tts") {
      const model = selectedModel.trim();
      const voice = activeVoiceId.trim();
      return model ? `${providerAlias}/${model}${voice ? `/${voice}` : ""}` : "";
    }
    if (providerId === "ollama-local") {
      const model = (selectedModel || "phonon:multilingual").trim();
      const voice = activeVoiceId.trim();
      return `${providerAlias}/${model}${voice && voice !== "default" ? `/${voice}` : ""}`;
    }
    if (config.hasModelSelector && selectedModel && activeVoiceId) return `${providerAlias}/${selectedModel}/${activeVoiceId}`;
    if (config.hasModelSelector && selectedModel) return `${providerAlias}/${selectedModel}`;
    if (activeVoiceId) return `${providerAlias}/${activeVoiceId}`;
    return "";
  });

  let ttsBody = $derived.by(() => {
    const b = { model: modelFull, input };
    if (config.hasLanguageHint && languageHint) b.language = languageHint;
    if (config.hasStyleInput && style.trim()) b.style = style.trim();
    if (responseFormat && responseFormat !== "json" && responseFormat !== "mp3") {
      b.response_format = responseFormat;
    }
    return b;
  });

  let outputExt = $derived(
    responseFormat === "pcm" ? "pcm" : responseFormat === "wav" || providerId === "ollama-local" ? "wav" : "mp3"
  );
  let curlSnippet = $derived(
    `curl -X POST ${endpoint}/v1/audio/speech${responseFormat === "json" ? "?response_format=json" : ""} \\\n  -H "Content-Type: application/json" \\\n  -H "Authorization: Bearer ${apiKey || "YOUR_KEY"}" \\\n  -d '${JSON.stringify(ttsBody)}' \\\n  ${responseFormat === "json" ? "" : `--output speech.${outputExt}`}`
  );

  let selectableModels = $derived.by(() => {
    const ttsModels = getModelsByProviderId(providerId).filter((m) => getModelKind(m) === "tts");
    return (config.modelsEndpoint && liveModels) || (ttsModels.length ? ttsModels : getModelsByProviderId(config.modelKey) || []);
  });

  let dropdownLangModels = $derived(
    getModelsByProviderId(providerId).filter((m) => getModelKind(m) === "tts")
  );

  async function handleRun() {
    if (!input.trim() || !modelFull) return;
    running = true;
    error = "";
    audioUrl = "";
    downloadUrl = "";
    jsonResponse = null;
    const start = Date.now();
    try {
      const headers = { "Content-Type": "application/json" };
      if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
      const url = `/api/v1/audio/speech${responseFormat === "json" ? "?response_format=json" : ""}`;
      const res = await fetch(url, {
        method: "POST",
        headers,
        body: JSON.stringify({ ...ttsBody, input: input.trim() }),
      });
      latency = Date.now() - start;
      if (!res.ok) {
        const d = await res.json().catch(() => ({}));
        error = d?.error?.message || d?.error || `HTTP ${res.status}`;
        return;
      }

      if (responseFormat === "json") {
        const data = await res.json();
        jsonResponse = data;
        const format = data.format || "mp3";
        const audioBlob = await fetch(`data:audio/${format};base64,${data.audio}`).then((r) => r.blob());
        const objUrl = URL.createObjectURL(audioBlob);
        audioUrl = objUrl;
        downloadUrl = objUrl;
      } else if (responseFormat === "pcm") {
        const pcmBuffer = await res.arrayBuffer();
        const pcmBlob = new Blob([pcmBuffer], { type: "audio/pcm" });
        downloadUrl = URL.createObjectURL(pcmBlob);
        const wavBlob = pcmToWavBlob(pcmBuffer, 24000, 1);
        audioUrl = URL.createObjectURL(wavBlob);
      } else {
        const blob = await res.blob();
        const objUrl = URL.createObjectURL(blob);
        audioUrl = objUrl;
        downloadUrl = objUrl;
      }
    } catch (e) {
      error = e.message || "Network error";
    } finally {
      running = false;
    }
  }
</script>

<Card>
  <h2 class="text-lg font-semibold mb-4">Example</h2>

  <div class="flex flex-col gap-2.5">
    <Row label="Endpoint">
      <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
        <span class="w-full min-w-0 flex-1 px-3 py-1.5 text-sm font-mono text-text-main bg-sidebar rounded-lg truncate">
          {endpoint}/v1/audio/speech
        </span>
        {#if tunnelEndpoint}
          <button
            type="button"
            onclick={() => (useTunnel = !useTunnel)}
            title={useTunnel ? "Using tunnel" : "Using local"}
            class={`flex items-center gap-1 text-xs px-2 py-1.5 rounded-lg border shrink-0 transition-colors ${
              useTunnel ? "border-primary/40 bg-primary/10 text-primary" : "border-border text-text-muted hover:text-primary"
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
          {`${apiKey.slice(0, 8)}${"•".repeat(Math.min(20, Math.max(0, apiKey.length - 8)))}`}
        {:else if connectionCount > 0}
          <span class="text-text-muted italic">Using stored key(s) · {connectionCount} connection{connectionCount > 1 ? "s" : ""}</span>
        {:else}
          <span class="text-text-muted italic">No key configured</span>
        {/if}
      </span>
    </Row>

    {#if providerId === "selfhosted-tts"}
      <Row label="Model">
        <input
          value={selectedModel}
          oninput={(e) => (selectedModel = e.currentTarget.value)}
          placeholder="e.g. kokoro or Qwen3-TTS-12Hz-1.7B-CustomVoice-bf16"
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
        />
      </Row>
    {/if}

    {#if providerId !== "selfhosted-tts" && config.hasModelSelector && (config.modelKey || dropdownLangModels.length > 0)}
      <Row label="Model">
        <select
          value={selectedModel}
          onchange={(e) => (selectedModel = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each selectableModels as m (m.id)}
            <option value={m.id}>{m.name || m.id}</option>
          {/each}
        </select>
      </Row>
    {/if}

    {#if config.hasLanguageHint}
      <Row label="Language">
        <select
          value={languageHint}
          onchange={(e) => (languageHint = e.currentTarget.value)}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          <option value="">Auto-detect</option>
          {#each config.languageOptions || GOOGLE_TTS_LANGUAGES as l (typeof l === "string" ? l : l.id)}
            {#if typeof l === "string"}
              <option value={l}>{l}</option>
            {:else}
              <option value={l.name}>{l.name}</option>
            {/if}
          {/each}
        </select>
      </Row>
    {/if}

    {#if config.hasBrowseButton}
      <Row label="Language">
        <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
          <button
            type="button"
            onclick={openModal}
            class="w-full min-w-0 flex-1 px-3 py-1.5 text-sm border border-border rounded-lg bg-background font-mono truncate text-left hover:border-primary/40 transition-colors"
          >
            {#if selectedLang}
              <span class="text-text-main">{languages.find((l) => l.code === selectedLang)?.name || selectedLang}</span>
            {:else}
              <span class="text-text-muted">No language selected</span>
            {/if}
          </button>
          <button
            type="button"
            onclick={openModal}
            class="flex w-full items-center justify-center gap-1 text-xs px-2.5 py-1.5 rounded-lg border border-border text-text-muted hover:text-primary hover:border-primary/40 transition-colors sm:w-auto sm:shrink-0"
          >
            <span class="material-symbols-outlined text-[14px]">language</span>
            Select language
          </button>
        </div>
      </Row>
    {/if}

    {#if countryVoices.length > 0}
      <Row label="Voice">
        <div class="flex flex-wrap gap-1.5">
          {#each countryVoices as v (v.id)}
            <button
              type="button"
              onclick={() => {
                selectedVoice = v.id;
                selectedVoiceName = v.name;
                if (config.hasVoiceIdInput) voiceId = v.id;
              }}
              class={`px-2.5 py-1 rounded-full text-xs border transition-colors ${
                selectedVoice === v.id
                  ? "bg-primary/15 border-primary/40 text-primary font-medium"
                  : "border-border text-text-muted hover:text-primary hover:border-primary/40"
              }`}
            >
              {v.name}{v.language ? ` · ${v.language}` : ""}{v.gender ? ` · ${v.gender[0].toUpperCase()}` : ""}
              {#if v.free_users_allowed === true}
                <span class="ml-1.5 px-1 py-0.5 text-[9px] font-semibold rounded bg-green-500/15 text-green-700 border border-green-500/20">Free</span>
              {/if}
              {#if v.free_users_allowed === false}
                <span class="ml-1.5 px-1 py-0.5 text-[9px] font-semibold rounded bg-amber-500/15 text-amber-700 border border-amber-500/20">Paid</span>
              {/if}
            </button>
          {/each}
        </div>
      </Row>
    {/if}

    {#if config.hasVoiceIdInput}
      <Row label="Voice ID">
        <div class="flex flex-col gap-1">
          <div class="relative">
            <input
              value={voiceId}
              oninput={(e) => {
                voiceId = e.currentTarget.value;
                selectedVoice = e.currentTarget.value;
              }}
              placeholder={providerId === "selfhosted-tts" || providerId === "ollama-local"
                ? "e.g. Zoey, Easton, Freya, or default"
                : "e.g. CwhRBWXzGAHq8TQ4Fs17"}
              class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
            />
            {#if voiceId}
              <button
                type="button"
                onclick={() => {
                  voiceId = "";
                  selectedVoice = "";
                }}
                class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
              >
                <span class="material-symbols-outlined text-[14px]">close</span>
              </button>
            {/if}
          </div>
        </div>
      </Row>
    {/if}

    {#if config.hasLanguageDropdown}
      <Row label="Language">
        <select
          value={selectedVoice}
          onchange={(e) => {
            const val = e.currentTarget.value;
            const m = dropdownLangModels.find((x) => x.id === val);
            selectedVoice = val;
            selectedVoiceName = m?.name || val;
          }}
          class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        >
          {#each dropdownLangModels as m (m.id)}
            <option value={m.id}>{m.name || m.id}</option>
          {/each}
        </select>
      </Row>
    {/if}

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

    {#if config.hasStyleInput}
      <Row label={translate("Style")}>
        <div class="relative">
          <textarea
            value={style}
            oninput={(e) => (style = e.currentTarget.value)}
            placeholder={translate("e.g. a warm, gentle voice, speaking slowly with a British accent")}
            rows={2}
            class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary resize-none"
          ></textarea>
          {#if style}
            <button
              type="button"
              onclick={() => (style = "")}
              class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
            >
              <span class="material-symbols-outlined text-[14px]">close</span>
            </button>
          {/if}
        </div>
      </Row>
    {/if}

    <Row label="Output Format">
      <select
        value={responseFormat}
        onchange={(e) => (responseFormat = e.currentTarget.value)}
        class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
      >
        {#each formatOptions as opt (opt.value)}
          <option value={opt.value}>{opt.label}</option>
        {/each}
      </select>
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
            {running ? "Generating..." : "Run"}
          </button>
        </div>
      </div>
      <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all">{curlSnippet}</pre>
    </div>

    {#if error}
      <p class="text-xs text-red-500 break-words">{error}</p>
    {/if}

    {#if audioUrl}
      <div>
        <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between mb-1.5">
          <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">
            Response {#if latency}<span class="font-normal normal-case">&#9889; {latency}ms</span>{/if}
          </span>
          <a
            href={downloadUrl || audioUrl}
            download={`speech.${outputExt}`}
            class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
          >
            <span class="material-symbols-outlined text-[14px]">download</span>
            Download
          </a>
        </div>
        <audio controls src={audioUrl} class="w-full"></audio>

        {#if jsonResponse}
          <div class="mt-3">
            <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between mb-1.5">
              <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">JSON Response</span>
            </div>
            <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all">{JSON.stringify({ format: jsonResponse.format, audio: jsonResponse.audio ? `${jsonResponse.audio.substring(0, 100)}...` : "" }, null, 2)}</pre>
          </div>
        {/if}
      </div>
    {:else}
      <div>
        <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">Response</span>
        <pre class="mt-1.5 bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all opacity-50">{DEFAULT_TTS_RESPONSE_EXAMPLE}</pre>
      </div>
    {/if}
  </div>
</Card>

<Modal isOpen={modalOpen} onClose={() => (modalOpen = false)} title="Select Language" size="md">
  <div class="flex flex-col gap-3">
    <input
      use:autofocus
      value={modalSearch}
      oninput={(e) => (modalSearch = e.currentTarget.value)}
      placeholder="Search language..."
      aria-label="Search language"
      class="w-full px-3 py-2 text-sm border border-border rounded-[12px] lg-inset focus:outline-none focus:border-primary"
    />
    <div class="max-h-[50vh] overflow-y-auto">
      {#if modalError}
        <p role="alert" class="text-xs text-red-700 dark:text-red-400 px-2 py-1">{modalError}</p>
      {/if}
      {#if modalLoading}
        <p class="text-xs text-text-muted px-2 py-3">Loading...</p>
      {:else}
        <div class="flex flex-col gap-0.5">
          {#each filteredLanguages as c (c.code)}
            <button
              type="button"
              aria-pressed={selectedLang === c.code}
              onclick={() => handlePickLanguage(c)}
              class={`flex items-center justify-between w-full px-3 py-2 rounded-[10px] text-left hover:bg-surface-2 transition-colors ${
                selectedLang === c.code ? "bg-primary/10 text-primary" : ""
              }`}
            >
              <span class="text-sm">{c.name}</span>
              <div class="flex items-center gap-2 shrink-0">
                <span class="text-xs text-text-muted">{c.voices.length} voices</span>
                {#if selectedLang === c.code}
                  <span aria-hidden="true" class="material-symbols-outlined text-[16px] text-primary">check</span>
                {/if}
              </div>
            </button>
          {/each}
          {#if filteredLanguages.length === 0}
            <p class="text-xs text-text-muted px-2 py-3">No languages found.</p>
          {/if}
        </div>
      {/if}
    </div>
  </div>
</Modal>
