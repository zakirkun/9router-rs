<script>
  import { onMount } from "svelte";
  import { APP_CONFIG } from "$lib/shared/constants/config";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  let origin = $state("http://localhost:20128");
  const clip = useCopyToClipboard(1600);
  const baseUrl = $derived(`${origin}/v1`);

  onMount(() => {
    origin = window.location.origin;
  });
</script>

<section class="relative px-6 pt-32 pb-20 md:pt-40 md:pb-28">
  <div class="mx-auto grid max-w-7xl items-center gap-14 lg:grid-cols-[1.12fr_0.88fr] lg:gap-20">
    <div>
      <p class="text-sm font-medium text-[#e56a4a]">9Router · v{APP_CONFIG.version}</p>

      <h1 class="mt-5 text-5xl font-semibold leading-[1.04] tracking-tight text-white sm:text-6xl lg:text-7xl">
        One endpoint for
        <span class="block text-[#e56a4a]">every AI provider.</span>
      </h1>

      <p class="mt-7 max-w-xl text-lg leading-relaxed text-white/65">
        Route OpenAI, Anthropic, Gemini, and more through one local gateway. Translate protocols,
        fail over between accounts, and keep your CLI tools pointed at a single base URL.
      </p>

      <div class="mt-9 flex flex-col gap-3 sm:flex-row">
        <a
          href="/dashboard"
          class="inline-flex h-12 items-center justify-center gap-2 rounded-lg bg-[#e56a4a] px-6 text-base font-bold text-white shadow-[var(--shadow-soft)] transition-colors hover:bg-[#c24a2f]"
        >
          <span>Open Dashboard</span>
          <span aria-hidden="true" class="material-symbols-outlined text-[18px]">arrow_forward</span>
        </a>
        <a
          href="https://github.com/zakirkun/9router-rs"
          target="_blank"
          rel="noopener noreferrer"
          class="inline-flex h-12 items-center justify-center gap-2 rounded-lg border border-[#3a3a3a] bg-[#262626] px-6 text-base font-bold text-white transition-colors hover:bg-[#3a3a3a]"
        >
          <span aria-hidden="true" class="material-symbols-outlined text-[18px]">code</span>
          <span>View on GitHub</span>
        </a>
      </div>

      <p class="mt-6 text-sm text-white/45">Open source · MIT license · runs on your machine</p>
    </div>

    <div class="overflow-hidden rounded-2xl border border-[#3a3a3a] bg-[#262626] shadow-[var(--shadow-soft)]">
      <div class="flex items-center gap-2 border-b border-[#3a3a3a] px-4 py-3">
        <span aria-hidden="true" class="size-2.5 rounded-full bg-[#e56a4a]"></span>
        <span aria-hidden="true" class="size-2.5 rounded-full bg-white/20"></span>
        <span aria-hidden="true" class="size-2.5 rounded-full bg-white/20"></span>
        <span class="ml-2 font-mono text-xs text-white/45">local gateway</span>
      </div>

      <div class="space-y-6 p-5 sm:p-6">
        <div>
          <div class="text-sm text-white/50">Your base URL</div>
          <button
            type="button"
            onclick={() => clip.copy(baseUrl, "base-url")}
            class="mt-2 flex w-full items-center justify-between gap-3 rounded-xl border border-[#3a3a3a] bg-[#1a1a1a] px-4 py-3 text-left transition-colors hover:border-[#e56a4a]/60"
            title="Copy base URL"
          >
            <code class="truncate font-mono text-sm text-white">{baseUrl}</code>
            <span class="inline-flex shrink-0 items-center gap-1 text-xs font-semibold text-[#e56a4a]">
              <span aria-hidden="true" class="material-symbols-outlined text-[15px]">
                {clip.copied === "base-url" ? "check" : "content_copy"}
              </span>
              <span>{clip.copied === "base-url" ? "Copied" : "Copy"}</span>
            </span>
          </button>
        </div>

        <div class="border-t border-[#3a3a3a] pt-5">
          <div class="text-sm text-white/50">Drop-in endpoints</div>
          <dl class="mt-3 space-y-2.5 font-mono text-xs">
            <div class="flex items-baseline justify-between gap-4">
              <dt class="text-white/45">OpenAI</dt>
              <dd class="truncate text-white/85">/v1/chat/completions</dd>
            </div>
            <div class="flex items-baseline justify-between gap-4">
              <dt class="text-white/45">Anthropic</dt>
              <dd class="truncate text-white/85">/v1/messages</dd>
            </div>
            <div class="flex items-baseline justify-between gap-4">
              <dt class="text-white/45">Gemini</dt>
              <dd class="truncate text-white/85">/v1beta/models</dd>
            </div>
          </dl>
        </div>

        <p class="border-t border-[#3a3a3a] pt-5 text-xs leading-relaxed text-white/45">
          Works with Claude Code, OpenAI Codex, Cline, Cursor, and OpenAI-compatible SDKs.
        </p>
      </div>
    </div>
  </div>
</section>
