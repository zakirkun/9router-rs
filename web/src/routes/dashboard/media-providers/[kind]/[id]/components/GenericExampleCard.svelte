<script>
  import { untrack } from "svelte";
  import { Card } from "$lib/shared/components";
  import { AI_PROVIDERS, MEDIA_PROVIDER_KINDS, getProviderAlias, resolveProviderId } from "$lib/shared/constants/providers";
  import { getModelsByProviderId, getModelKind } from "$lib/shared/constants/models";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { KIND_EXAMPLE_CONFIG } from "./exampleShared";
  import Row from "./ExampleRow.svelte";

  const CLOUDFLARE_TEST_IMAGE_URL = "https://pub-1fb693cb11cc46b2b2f656f51e015a2c.r2.dev/dog.png";
  const CLOUDFLARE_TEST_MASK_URL = "https://pub-1fb693cb11cc46b2b2f656f51e015a2c.r2.dev/dog-mask.png";
  const HUGGINGFACE_TEST_IMAGE_URL = CLOUDFLARE_TEST_IMAGE_URL;
  const KIND_NEEDS_MODEL = new Set(["image", "video", "music", "imageToText", "systemone"]);

  function getImageEditDefaults(providerId, modelId) {
    if (providerId === "huggingface") return { image: HUGGINGFACE_TEST_IMAGE_URL };
    if (providerId !== "cloudflare-ai") return {};
    if (modelId === "@cf/runwayml/stable-diffusion-v1-5-img2img") return { image: CLOUDFLARE_TEST_IMAGE_URL };
    if (modelId === "@cf/runwayml/stable-diffusion-v1-5-inpainting") {
      return { image: CLOUDFLARE_TEST_IMAGE_URL, mask_image: CLOUDFLARE_TEST_MASK_URL };
    }
    return {};
  }

  function toImagePreviewSrc(value) {
    const trimmed = typeof value === "string" ? value.trim() : "";
    if (!trimmed) return "";
    if (/^(data:image\/|https?:\/\/)/i.test(trimmed)) return trimmed;
    return `data:image/png;base64,${trimmed}`;
  }

  function maskB64(obj) {
    if (!obj || typeof obj !== "object") return obj;
    if (Array.isArray(obj)) return obj.map(maskB64);
    const out = {};
    for (const [k, v] of Object.entries(obj)) {
      if (k === "b64_json" && typeof v === "string" && v.length > 100) {
        out[k] = `<${v.length} chars base64>`;
      } else if (typeof v === "string" && v.length > 100 && /^data:[^,]+,/.test(v)) {
        out[k] = `<${v.length} chars data URI>`;
      } else {
        out[k] = maskB64(v);
      }
    }
    return out;
  }

  let { providerId, kind } = $props();

  let providerAlias = $derived(getProviderAlias(providerId));
  let resolvedId = $derived(resolveProviderId(providerAlias));
  let safeProviderAlias = $derived(resolvedId === providerId ? providerAlias : providerId);
  let kindConfig = $derived(MEDIA_PROVIDER_KINDS.find((k) => k.id === kind));
  let exConfig = $derived(KIND_EXAMPLE_CONFIG[kind]);
  let safeExConfig = $derived(exConfig || {});
  let formats = $derived(kind === "webFetch" ? AI_PROVIDERS[providerId]?.fetchConfig?.formats : null);
  let hasFormats = $derived(Array.isArray(formats) && formats.length > 0);
  let extraFields = $derived(
    (safeExConfig.extraFields || []).map((field) =>
      field.key === "format" && hasFormats
        ? { ...field, options: formats, default: formats.includes(field.default) ? field.default : formats[0] }
        : field
    )
  );

  let kindModels = $derived(getModelsByProviderId(providerId).filter((m) => getModelKind(m) === kind));
  let needsModel = $derived(KIND_NEEDS_MODEL.has(kind));
  let allowManualModel = $derived(needsModel && kindModels.length === 0);

  let selectedModel = $state("");
  let input = $state("");
  let question = $state("Does this request require urgent attention?");
  let refImage = $state("");
  let maskImage = $state("");
  let extraValues = $state({});
  let apiKey = $state("");
  let useTunnel = $state(false);
  let localEndpoint = $state("");
  let tunnelEndpoint = $state("");
  let result = $state(null);
  let progress = $state(null);
  let partialImage = $state(null);
  let imageOutputFormat = $state("json");
  let binaryImageUrl = $state("");
  let running = $state(false);
  let error = $state("");
  let connections = $state([]);
  let pinnedConnectionId = $state("");

  const clipCurl = useCopyToClipboard();
  const clipRes = useCopyToClipboard();

  $effect(() => {
    const pid = providerId;
    const k = kind;
    const firstModel = kindModels[0]?.id ?? "";
    const defInput = safeExConfig.defaultInput || "";
    const defaults = extraFields.reduce((acc, f) => {
      acc[f.key] = f.default ?? "";
      return acc;
    }, {});

    untrack(() => {
      void k;
      selectedModel = firstModel;
      input = defInput;
      extraValues = defaults;
      localEndpoint = window.location.origin;
      fetch("/api/keys")
        .then((r) => r.json())
        .then((d) => {
          apiKey = (d.keys || []).find((x) => x.isActive !== false)?.key || "";
        })
        .catch(() => {});
      fetch("/api/tunnel/status")
        .then((r) => r.json())
        .then((d) => {
          if (d.publicUrl) tunnelEndpoint = d.publicUrl;
        })
        .catch(() => {});
      fetch("/api/providers/client")
        .then((r) => r.json())
        .then((d) => {
          connections = (d.connections || []).filter((c) => c.provider === pid && c.isActive !== false);
        })
        .catch(() => {});
    });
  });

  let selectedModelObj = $derived(kindModels.find((m) => m.id === selectedModel));
  let supportsEdit = $derived(!!selectedModelObj?.capabilities?.includes("edit"));
  let supportsMask = $derived(!!selectedModelObj?.capabilities?.includes("mask"));

  let endpoint = $derived(useTunnel ? tunnelEndpoint : localEndpoint);
  let apiPath = $derived(kindConfig?.endpoint?.path || "");
  let modelFull = $derived(
    !needsModel
      ? safeProviderAlias
      : selectedModel
        ? `${safeProviderAlias}/${selectedModel}`
        : allowManualModel
          ? ""
          : safeProviderAlias
  );
  let imageEditDefaults = $derived(getImageEditDefaults(providerId, selectedModel));
  let effectiveRefImage = $derived(refImage.trim() || imageEditDefaults.image || "");
  let effectiveMaskImage = $derived(maskImage.trim() || imageEditDefaults.mask_image || "");
  let refImagePreviewSrc = $derived(toImagePreviewSrc(effectiveRefImage));
  let maskImagePreviewSrc = $derived(toImagePreviewSrc(effectiveMaskImage));

  let effectiveExtraValues = $derived(
    hasFormats && !formats.includes(extraValues.format)
      ? { ...extraValues, format: extraFields.find((field) => field.key === "format")?.default }
      : extraValues
  );

  let extraBodyFromFields = $derived(
    Object.entries(effectiveExtraValues).reduce((acc, [k, v]) => {
      if (v === "" || v === null || v === undefined) return acc;
      if (typeof v === "number" && Number.isNaN(v)) return acc;
      acc[k] = v;
      return acc;
    }, {})
  );

  let isFieldsShape = $derived(selectedModelObj?.payloadShape === "fields");
  let systemoneQuestions = $derived(
    kind === "systemone"
      ? isFieldsShape
        ? {
            fields: {
              summary: {
                type: "text",
                instructions: question.trim() || "Extract the key request summary.",
              },
            },
          }
        : {
            questions: {
              is_urgent: {
                type: "noul",
                instructions: question.trim() || "Does this request require urgent attention?",
              },
            },
          }
      : {}
  );

  let requestBody = $derived(
    exConfig
      ? {
          model: modelFull,
          [exConfig.bodyKey]: input,
          ...exConfig.extraBody,
          ...extraBodyFromFields,
          ...systemoneQuestions,
          ...(supportsEdit && effectiveRefImage ? { image: effectiveRefImage } : {}),
          ...(supportsMask && effectiveMaskImage ? { mask_image: effectiveMaskImage } : {}),
        }
      : {}
  );

  let wantBinary = $derived(kind === "image" && imageOutputFormat === "binary");
  let useStreaming = $derived(kind === "image" && providerId === "codex" && !wantBinary);
  let apiPathWithQuery = $derived(`${apiPath}${wantBinary ? "?response_format=binary" : ""}`);
  let headersPreview = $derived(
    `-H "Content-Type: application/json" \\\n  -H "Authorization: Bearer ${apiKey || "YOUR_KEY"}"${pinnedConnectionId ? ` \\\n  -H "x-connection-id: ${pinnedConnectionId}"` : ""}${useStreaming ? ` \\\n  -H "Accept: text/event-stream"` : ""}`
  );
  let curlSnippet = $derived(
    kindConfig
      ? `curl -X ${kindConfig.endpoint.method} ${endpoint}${apiPathWithQuery} \\\n  ${headersPreview} \\\n  -d '${JSON.stringify(requestBody)}'${wantBinary ? " \\\n  --output image.png" : ""}`
      : ""
  );

  async function handleRun() {
    if (!input.trim() || !modelFull || !kindConfig) return;
    running = true;
    error = "";
    result = null;
    progress = null;
    partialImage = null;
    if (binaryImageUrl) {
      try {
        URL.revokeObjectURL(binaryImageUrl);
      } catch {}
      binaryImageUrl = "";
    }
    const start = Date.now();
    try {
      const headers = { "Content-Type": "application/json" };
      if (apiKey) headers["Authorization"] = `Bearer ${apiKey}`;
      if (pinnedConnectionId) headers["x-connection-id"] = pinnedConnectionId;
      if (useStreaming) headers["Accept"] = "text/event-stream";
      const body = { ...requestBody, model: modelFull };
      const res = await fetch(`/api${apiPathWithQuery}`, {
        method: kindConfig.endpoint.method,
        headers,
        body: JSON.stringify(body),
      });
      if (!res.ok) {
        const data = await res.json().catch(() => ({}));
        error = data?.error?.message || data?.error || `HTTP ${res.status}`;
        return;
      }
      const ctype = res.headers.get("content-type") || "";
      if (ctype.startsWith("image/")) {
        const blob = await res.blob();
        binaryImageUrl = URL.createObjectURL(blob);
        result = { data: { binary: true, mime: ctype, size: blob.size }, latencyMs: Date.now() - start };
        return;
      }
      const isSse = ctype.includes("text/event-stream");
      if (isSse && res.body) {
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buf = "";
        let finalData = null;
        let streamErr = null;
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buf += decoder.decode(value, { stream: true });
          let sep;
          while ((sep = buf.indexOf("\n\n")) !== -1) {
            const block = buf.slice(0, sep);
            buf = buf.slice(sep + 2);
            let evt = null,
              dataStr = "";
            for (const line of block.split("\n")) {
              if (line.startsWith("event:")) evt = line.slice(6).trim();
              else if (line.startsWith("data:")) dataStr += line.slice(5).trim();
            }
            if (!evt) continue;
            try {
              const payload = dataStr ? JSON.parse(dataStr) : {};
              if (evt === "progress") progress = payload;
              else if (evt === "partial_image") partialImage = payload;
              else if (evt === "done") finalData = payload;
              else if (evt === "error") streamErr = payload?.message || "Stream error";
            } catch {}
          }
        }
        const latencyMs = Date.now() - start;
        if (streamErr) {
          error = streamErr;
          return;
        }
        if (finalData) result = { data: finalData, latencyMs };
      } else {
        const data = await res.json();
        result = { data, latencyMs: Date.now() - start };
      }
    } catch (e) {
      error = e.message || "Network error";
    } finally {
      running = false;
    }
  }

  let resultJson = $derived(result ? JSON.stringify(maskB64(result.data), null, 2) : "");
  let videoUrl = $derived(result ? result.data?.video?.url || result.data?.data?.[0]?.url || null : null);
  let visibleExtraFields = $derived(
    extraFields.filter(
      (f) => kindModels.length === 0 || (Array.isArray(selectedModelObj?.params) && selectedModelObj.params.includes(f.key))
    )
  );
</script>

{#if kindConfig && exConfig}
  <Card>
    <h2 class="text-lg font-semibold mb-4">Example</h2>
    <div class="flex flex-col gap-2.5">
      {#if kindModels.length > 0}
        <Row label="Model">
          <select
            value={selectedModel}
            onchange={(e) => (selectedModel = e.currentTarget.value)}
            class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          >
            {#each kindModels as m (m.id)}
              <option value={m.id}>{m.name || m.id}</option>
            {/each}
          </select>
        </Row>
      {:else if allowManualModel}
        <Row label="Model">
          <input
            value={selectedModel}
            oninput={(e) => (selectedModel = e.currentTarget.value)}
            placeholder="Enter model id (provider-specific)"
            class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary font-mono"
          />
        </Row>
      {/if}

      <Row label="Endpoint">
        <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
          <span class="w-full min-w-0 flex-1 px-3 py-1.5 text-sm font-mono text-text-main bg-sidebar rounded-lg truncate">
            {endpoint}{apiPath}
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

      {#if connections.length > 0}
        <Row label="Connection">
          <select
            value={pinnedConnectionId}
            onchange={(e) => (pinnedConnectionId = e.currentTarget.value)}
            class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          >
            <option value="">Auto (by priority)</option>
            {#each connections as c (c.id)}
              {@const plan = c.providerSpecificData?.chatgptPlanType}
              {@const label = c.email || c.name || c.id.slice(0, 8)}
              <option value={c.id}>{label}{plan ? ` [${plan}]` : ""}</option>
            {/each}
          </select>
        </Row>
      {/if}

      <Row label={exConfig.inputLabel}>
        <div class="relative">
          <input
            value={input}
            oninput={(e) => (input = e.currentTarget.value)}
            placeholder={exConfig.inputPlaceholder}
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

      {#if kind === "systemone"}
        <Row label="Question">
          <div class="relative">
            <input
              value={question}
              oninput={(e) => (question = e.currentTarget.value)}
              placeholder="Enter evaluation question or criteria"
              class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
            />
            {#if question}
              <button
                type="button"
                onclick={() => (question = "")}
                class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
              >
                <span class="material-symbols-outlined text-[14px]">close</span>
              </button>
            {/if}
          </div>
        </Row>
      {/if}

      {#if supportsEdit}
        <Row label="Ref Image (URL)">
          <div class="flex flex-col gap-2">
            <div class="relative">
              <input
                value={refImage}
                oninput={(e) => (refImage = e.currentTarget.value)}
                placeholder={imageEditDefaults.image || "https://example.com/source.png"}
                class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
              />
              {#if refImage}
                <button
                  type="button"
                  onclick={() => (refImage = "")}
                  class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
                >
                  <span class="material-symbols-outlined text-[14px]">close</span>
                </button>
              {/if}
            </div>
            {#if refImagePreviewSrc}
              <img
                src={refImagePreviewSrc}
                alt="Reference"
                class="max-h-40 rounded-lg border border-border object-contain bg-sidebar"
                onerror={(e) => {
                  e.currentTarget.style.display = "none";
                }}
                onload={(e) => {
                  e.currentTarget.style.display = "block";
                }}
                loading="lazy"
                decoding="async"
              />
            {/if}
          </div>
        </Row>
      {/if}

      {#if supportsMask}
        <Row label="Mask (URL)">
          <div class="flex flex-col gap-2">
            <div class="relative">
              <input
                value={maskImage}
                oninput={(e) => (maskImage = e.currentTarget.value)}
                placeholder={imageEditDefaults.mask_image || "https://example.com/mask.png"}
                class="w-full px-3 py-1.5 pr-7 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
              />
              {#if maskImage}
                <button
                  type="button"
                  onclick={() => (maskImage = "")}
                  class="absolute right-2 top-1/2 -translate-y-1/2 text-text-muted hover:text-primary transition-colors"
                >
                  <span class="material-symbols-outlined text-[14px]">close</span>
                </button>
              {/if}
            </div>
            {#if maskImagePreviewSrc}
              <img
                src={maskImagePreviewSrc}
                alt="Mask"
                class="max-h-40 rounded-lg border border-border object-contain bg-sidebar"
                onerror={(e) => {
                  e.currentTarget.style.display = "none";
                }}
                onload={(e) => {
                  e.currentTarget.style.display = "block";
                }}
                loading="lazy"
                decoding="async"
              />
            {/if}
          </div>
        </Row>
      {/if}

      {#each visibleExtraFields as f (f.key)}
        <Row label={f.label}>
          {#if f.type === "select"}
            <select
              value={effectiveExtraValues[f.key] ?? ""}
              onchange={(e) => (extraValues = { ...extraValues, [f.key]: e.currentTarget.value })}
              class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
            >
              {#each f.options || [] as opt (opt)}
                <option value={opt}>{opt === "" ? "(default)" : opt}</option>
              {/each}
            </select>
          {:else if f.type === "text"}
            <input
              type="text"
              value={extraValues[f.key] ?? ""}
              placeholder={f.placeholder}
              oninput={(e) => (extraValues = { ...extraValues, [f.key]: e.currentTarget.value })}
              class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
            />
          {:else if f.type === "image"}
            <div class="flex gap-2 items-center">
              <input
                type="text"
                value={extraValues[f.key] ?? ""}
                placeholder="https://… or click Upload"
                oninput={(e) => (extraValues = { ...extraValues, [f.key]: e.currentTarget.value })}
                class="flex-1 min-w-0 px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
              />
              <label class="shrink-0 inline-flex items-center gap-1 px-3 py-1.5 text-sm border border-border rounded-lg bg-background hover:bg-accent cursor-pointer transition-colors">
                <span class="material-symbols-outlined text-[16px]">upload</span>
                Upload
                <input
                  type="file"
                  accept="image/*"
                  class="hidden"
                  onchange={(e) => {
                    const file = e.currentTarget.files?.[0];
                    if (!file) return;
                    const reader = new FileReader();
                    reader.onload = () => (extraValues = { ...extraValues, [f.key]: String(reader.result || "") });
                    reader.readAsDataURL(file);
                  }}
                />
              </label>
            </div>
          {:else if f.type === "boolean"}
            <label class="inline-flex items-center gap-2 text-sm text-text-main">
              <input
                type="checkbox"
                checked={extraValues[f.key] === true}
                onchange={(e) => (extraValues = { ...extraValues, [f.key]: e.currentTarget.checked })}
                class="size-4 accent-primary"
              />
              {extraValues[f.key] ? "Enabled" : "Disabled"}
            </label>
          {:else}
            <input
              type="number"
              value={extraValues[f.key] ?? ""}
              min={f.min}
              max={f.max}
              oninput={(e) =>
                (extraValues = {
                  ...extraValues,
                  [f.key]: e.currentTarget.value === "" ? "" : Number(e.currentTarget.value),
                })}
              class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
            />
          {/if}
        </Row>
      {/each}

      {#if kind === "image"}
        <Row label="Output Format">
          <select
            value={imageOutputFormat}
            onchange={(e) => (imageOutputFormat = e.currentTarget.value)}
            class="w-full px-3 py-1.5 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
          >
            <option value="json">JSON (Base64)</option>
            <option value="binary">Binary File</option>
          </select>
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

      {#if (running || progress) && useStreaming}
        <div class="flex flex-col gap-2 px-3 py-2 rounded-lg bg-sidebar border border-border sm:flex-row sm:items-center sm:gap-3">
          <span class="material-symbols-outlined text-[16px] text-primary" style={running ? "animation: spin 1s linear infinite;" : undefined}>
            {running ? "progress_activity" : "check_circle"}
          </span>
          <span class="text-xs text-text-muted">
            {progress?.stage || "starting"}
            {!running && progress?.bytesReceived ? ` · ${(progress.bytesReceived / 1024).toFixed(1)} KB` : ""}
          </span>
        </div>
      {/if}

      {#if partialImage?.b64_json && !result}
        <div>
          <span class="text-xs font-semibold text-text-muted uppercase tracking-wider">Partial preview</span>
          <img
            src={`data:image/png;base64,${partialImage.b64_json}`}
            alt="Partial"
            class="max-w-full rounded-lg border border-border mt-1.5 opacity-80"
            loading="lazy"
            decoding="async"
          />
        </div>
      {/if}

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

        {#if kind === "image" && (binaryImageUrl || result?.data?.data?.[0])}
          {@const imgSrc =
            binaryImageUrl ||
            (result?.data?.data?.[0]?.b64_json
              ? `data:image/png;base64,${result.data.data[0].b64_json}`
              : result?.data?.data?.[0]?.url || "")}
          <div class="mb-2">
            <div class="flex items-center justify-end mb-1.5">
              <a
                href={imgSrc}
                download="image.png"
                class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
              >
                <span class="material-symbols-outlined text-[14px]">download</span>
                Download
              </a>
            </div>
            <img src={imgSrc} alt="Generated" class="max-w-full rounded-lg border border-border" loading="lazy" decoding="async" />
          </div>
        {/if}

        {#if kind === "video" && videoUrl}
          <div class="mb-2">
            <div class="flex items-center justify-end mb-1.5">
              <a
                href={videoUrl}
                download="video.mp4"
                class="inline-flex items-center gap-1 text-xs text-text-muted hover:text-primary transition-colors"
              >
                <span class="material-symbols-outlined text-[14px]">download</span>
                Download
              </a>
            </div>
            <!-- svelte-ignore a11y_media_has_caption -->
            <video controls src={videoUrl} class="max-w-full rounded-lg border border-border"></video>
          </div>
        {/if}

        <pre class="bg-sidebar rounded-lg px-3 py-2.5 text-xs font-mono text-text-main overflow-x-auto whitespace-pre-wrap break-all opacity-70">{result ? resultJson : exConfig.defaultResponse}</pre>
      </div>
    </div>
  </Card>
{/if}
