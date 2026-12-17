<script>
  import { untrack } from "svelte";
  import { Card, ModelSelectModal } from "$lib/shared/components";
  import { getProviderIconSrc, markProviderIconMissing } from "$lib/shared/utils/providerIcon";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import ApiKeySelect from "./ApiKeySelect.svelte";

  let {
    toolId,
    tool,
    isExpanded,
    onToggle,
    baseUrl,
    apiKeys,
    activeProviders = [],
    cloudEnabled = false,
    tunnelEnabled = false,
  } = $props();

  let copiedField = $state(null);
  let showModelModal = $state(false);
  let modelValue = $state("");

  // Initialize state directly with computed value - no need for useEffect
  let selectedApiKey = $state(untrack(() => (apiKeys?.length > 0 ? apiKeys[0].key : "")));

  const replaceVars = (text) => {
    const keyToUse = (selectedApiKey && selectedApiKey.trim())
      ? selectedApiKey
      : (!cloudEnabled ? "sk_9router" : "your-api-key");

    // Add /v1 suffix only if not already present (DRY - avoid duplicate)
    const normalizedBaseUrl = baseUrl || "http://localhost:20128";
    const baseUrlWithV1 = normalizedBaseUrl.endsWith("/v1")
      ? normalizedBaseUrl
      : `${normalizedBaseUrl}/v1`;

    return text
      .replace(/\{\{baseUrl\}\}/g, baseUrlWithV1)
      .replace(/\{\{apiKey\}\}/g, keyToUse)
      .replace(/\{\{model\}\}/g, modelValue || "provider/model-id");
  };

  const { copy: copyToClipboard } = useCopyToClipboard();

  const handleCopy = async (text, field) => {
    await copyToClipboard(replaceVars(text), `toolcard-${field}`);
    copiedField = field;
    setTimeout(() => (copiedField = null), 2000);
  };

  const handleSelectModel = (model) => {
    modelValue = model.value;
  };

  const hasActiveProviders = $derived(activeProviders.length > 0);

  const canShowGuide = $derived.by(() => {
    if (tool.requiresExternalUrl && !cloudEnabled && !tunnelEnabled) return false;
    if (tool.requiresCloud && !cloudEnabled) return false;
    return true;
  });

  const iconSrc = $derived(getProviderIconSrc(toolId));

  const getNoteStyle = (note) => {
    const isWarning = note.type === "warning";
    const isError = note.type === "cloudCheck" && !cloudEnabled && !tunnelEnabled;

    let bgClass = "bg-blue-500/10 border-blue-500/30";
    let textClass = "text-blue-600 dark:text-blue-400";
    let iconClass = "text-blue-500";
    let icon = "info";

    if (isWarning) {
      bgClass = "bg-yellow-500/10 border-yellow-500/30";
      textClass = "text-yellow-600 dark:text-yellow-400";
      iconClass = "text-yellow-500";
      icon = "warning";
    } else if (isError) {
      bgClass = "bg-red-500/10 border-red-500/30";
      textClass = "text-red-600 dark:text-red-400";
      iconClass = "text-red-500";
      icon = "error";
    }

    return { bgClass, textClass, iconClass, icon };
  };
</script>

<Card padding="xs" class="overflow-hidden overflow-x-hidden">
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-center justify-between hover:cursor-pointer" onclick={onToggle}>
    <div class="flex items-center gap-3">
      <div class="size-8 rounded-lg flex items-center justify-center shrink-0">
        {#if tool.image}
          <img
            src={tool.image}
            alt={tool.name}
            width={32}
            height={32}
            class="size-8 object-contain rounded-lg"
            sizes="32px"
            onerror={(e) => { e.currentTarget.style.display = "none"; }}
            loading="lazy"
            decoding="async"
          />
        {:else if tool.icon}
          <span class="material-symbols-outlined text-xl" style:color={tool.color}>{tool.icon}</span>
        {:else if !iconSrc}
          <span class="text-xs font-bold" style:color={tool.color}>{(toolId || "?").slice(0, 2).toUpperCase()}</span>
        {:else}
          <img
            src={iconSrc}
            alt={tool.name}
            width={32}
            height={32}
            class="size-8 object-contain rounded-lg"
            sizes="32px"
            onerror={(e) => {
              markProviderIconMissing(toolId);
              e.currentTarget.style.display = "none";
            }}
            loading="lazy"
            decoding="async"
          />
        {/if}
      </div>
      <div class="min-w-0">
        <h3 class="font-medium text-sm">{tool.name}</h3>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>expand_more</span>
  </div>

  {#if isExpanded}
    <div class="mt-6 pt-6 border-t border-border">
      {#if !tool.guideSteps}
        <p class="text-text-muted text-sm">Coming soon...</p>
      {:else}
        <div class="flex flex-col gap-4">
          {#if tool.notes && tool.notes.length > 0}
            <div class="flex flex-col gap-2 mb-4">
              {#each tool.notes as note, index (index)}
                {#if !(note.type === "cloudCheck" && (cloudEnabled || tunnelEnabled))}
                  {@const noteStyle = getNoteStyle(note)}
                  <div class={`flex items-start gap-3 p-3 rounded-lg border ${noteStyle.bgClass}`}>
                    <span class={`material-symbols-outlined text-lg ${noteStyle.iconClass}`}>{noteStyle.icon}</span>
                    <p class={`text-sm ${noteStyle.textClass}`}>{note.text}</p>
                  </div>
                {/if}
              {/each}
            </div>
          {/if}

          {#if canShowGuide}
            {#each tool.guideSteps as item (item.step)}
              <div class="flex items-start gap-4">
                <div
                  class="size-8 rounded-full flex items-center justify-center shrink-0 text-sm font-semibold text-white"
                  style:background-color={tool.color}
                >
                  {item.step}
                </div>
                <div class="flex-1 min-w-0">
                  <p class="font-medium text-text-main">{item.title}</p>
                  {#if item.desc}
                    <p class="text-sm text-text-muted mt-0.5">{item.desc}</p>
                  {/if}
                  {#if item.type === "apiKeySelector"}
                    <div class="mt-2 flex flex-col sm:flex-row sm:items-center gap-2">
                      <ApiKeySelect value={selectedApiKey} onChange={(val) => (selectedApiKey = val)} {apiKeys} {cloudEnabled} className="flex-1" />
                    </div>
                  {/if}
                  {#if item.type === "modelSelector"}
                    <div class="mt-2 flex flex-col sm:flex-row sm:items-center gap-2">
                      <input
                        type="text"
                        value={modelValue}
                        oninput={(e) => (modelValue = e.currentTarget.value)}
                        placeholder="provider/model-id"
                        class="w-full sm:w-auto flex-1 px-3 py-2 bg-bg-secondary rounded-lg text-sm border border-border focus:outline-none focus:ring-1 focus:ring-primary/50"
                      />
                      <button
                        onclick={() => (showModelModal = true)}
                        disabled={!hasActiveProviders}
                        class={`shrink-0 px-3 py-2 rounded-lg border text-sm transition-colors ${
                          hasActiveProviders
                            ? "bg-bg-secondary border-border text-text-main hover:border-brand-500 cursor-pointer"
                            : "opacity-50 cursor-not-allowed border-border"
                        }`}
                      >
                        Select Model
                      </button>
                      {#if modelValue}
                        <button
                          onclick={() => handleCopy(modelValue, "model")}
                          class="shrink-0 px-3 py-2 bg-bg-secondary hover:bg-bg-tertiary rounded-lg border border-border transition-colors"
                        >
                          <span class="material-symbols-outlined text-lg">
                            {copiedField === "model" ? "check" : "content_copy"}
                          </span>
                        </button>
                        <button
                          onclick={() => (modelValue = "")}
                          class="p-2 text-text-muted hover:text-red-500 rounded transition-colors"
                          title="Clear"
                        >
                          <span class="material-symbols-outlined text-lg">close</span>
                        </button>
                      {/if}
                    </div>
                  {/if}
                  {#if item.value}
                    <div class="mt-2 flex flex-col sm:flex-row sm:items-center gap-2">
                      <code class="w-full sm:w-auto flex-1 px-3 py-2 bg-bg-secondary rounded-lg text-sm font-mono border border-border truncate">
                        {replaceVars(item.value)}
                      </code>
                      {#if item.copyable}
                        <button
                          onclick={() => handleCopy(item.value, `${item.step}-${item.title}`)}
                          class="shrink-0 px-3 py-2 bg-bg-secondary hover:bg-bg-tertiary rounded-lg border border-border transition-colors"
                        >
                          <span class="material-symbols-outlined text-lg">
                            {copiedField === `${item.step}-${item.title}` ? "check" : "content_copy"}
                          </span>
                        </button>
                      {/if}
                    </div>
                  {/if}
                </div>
              </div>
            {/each}
          {/if}

          {#if canShowGuide && tool.codeBlock}
            <div class="mt-2">
              <div class="flex items-center justify-between mb-2">
                <span class="text-xs text-text-muted uppercase tracking-wide">{tool.codeBlock.language}</span>
                <button
                  onclick={() => handleCopy(tool.codeBlock.code, "codeblock")}
                  class="flex items-center gap-1 px-2 py-1 text-xs bg-bg-secondary hover:bg-bg-tertiary rounded border border-border transition-colors"
                >
                  <span class="material-symbols-outlined text-sm">
                    {copiedField === "codeblock" ? "check" : "content_copy"}
                  </span>
                  {copiedField === "codeblock" ? "Copied!" : "Copy"}
                </button>
              </div>
              <pre class="p-4 bg-bg-secondary rounded-lg border border-border overflow-x-auto"><code class="text-sm font-mono whitespace-pre">{replaceVars(tool.codeBlock.code)}</code></pre>
            </div>
          {/if}
        </div>
      {/if}
    </div>
  {/if}

  {#if showModelModal}
    <ModelSelectModal
      isOpen={showModelModal}
      onClose={() => (showModelModal = false)}
      onSelect={handleSelectModel}
      selectedModel={modelValue}
      {activeProviders}
      title="Select Model"
    />
  {/if}
</Card>
