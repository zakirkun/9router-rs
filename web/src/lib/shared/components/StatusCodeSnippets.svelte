<script>
  import { buildRequestSnippets } from "$lib/shared/utils/publicStatus";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { cn } from "$lib/shared/utils/cn";

  let {
    modelId = "",
    origin = "http://localhost:20128",
  } = $props();

  const TABS = [
    { id: "curl", label: "cURL" },
    { id: "openaiPython", label: "OpenAI Python" },
    { id: "openaiJs", label: "OpenAI JS" },
    { id: "anthropic", label: "Anthropic SDK" },
  ];

  let activeTab = $state("curl");
  const clip = useCopyToClipboard(1800);

  const snippets = $derived(buildRequestSnippets(modelId, origin));
  const currentCode = $derived(snippets[activeTab] || snippets.curl);
</script>

<div class="overflow-hidden rounded-[14px] lg-inset">
  <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border px-2.5 py-2">
    <div class="flex flex-wrap items-center gap-1" role="tablist" aria-label="Request snippet protocol">
      {#each TABS as tab (tab.id)}
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === tab.id}
          onclick={() => (activeTab = tab.id)}
          class={cn(
            "px-2.5 py-1 rounded-full text-xs font-medium transition-all",
            activeTab === tab.id
              ? "bg-white/90 dark:bg-white/14 text-text-main lg-segment-active"
              : "text-text-muted hover:text-text-main"
          )}
        >
          {tab.label}
        </button>
      {/each}
    </div>

    <button
      type="button"
      onclick={() => clip.copy(currentCode, activeTab)}
      class="inline-flex items-center gap-1.5 rounded-full px-2.5 py-1 text-xs font-medium text-text-muted hover:text-text-main hover:bg-black/[0.04] dark:hover:bg-white/[0.08] transition-colors"
    >
      <span aria-hidden="true" class="material-symbols-outlined text-[14px]">
        {clip.copied === activeTab ? "check" : "content_copy"}
      </span>
      <span>{clip.copied === activeTab ? "Copied" : "Copy"}</span>
    </button>
  </div>

  <pre class="overflow-x-auto p-3.5 font-mono text-[12px] leading-relaxed text-text-main"><code>{currentCode}</code></pre>
</div>
