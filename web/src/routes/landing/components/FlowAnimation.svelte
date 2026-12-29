<script>
  import { onMount } from "svelte";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";

  const CLI_TOOLS = [
    { id: "claude", name: "Claude Code", image: "/providers/claude.png" },
    { id: "codex", name: "OpenAI Codex", image: "/providers/codex.png" },
    { id: "cline", name: "Cline", image: "/providers/cline.png" },
    { id: "cursor", name: "Cursor", image: "/providers/cursor.png" },
  ];

  const PROVIDERS = [
    { id: "openai", name: "OpenAI", className: "bg-emerald-500 text-white" },
    { id: "anthropic", name: "Anthropic", className: "bg-orange-400 text-white" },
    { id: "gemini", name: "Gemini", className: "bg-blue-500 text-white" },
    { id: "github", name: "GitHub Copilot", className: "bg-gray-700 text-white" },
  ];

  let activeFlow = $state(0);

  onMount(() => {
    const reducedMotion = window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
    if (reducedMotion) return;
    const interval = setInterval(() => {
      activeFlow = (activeFlow + 1) % PROVIDERS.length;
    }, 2000);
    return () => clearInterval(interval);
  });
</script>

<section id="routing" class="border-t border-[#3a3a3a] px-6 py-24" aria-label="Request routing path">
  <div class="mx-auto max-w-7xl">
    <div class="max-w-2xl">
      <h2 class="text-3xl font-bold text-white md:text-4xl">Your tools stay the same. The route changes.</h2>
      <p class="mt-4 text-base leading-relaxed text-white/60 md:text-lg">
        Clients speak their native protocol. 9Router resolves the model, picks a healthy account,
        translates the payload, and streams the response back.
      </p>
    </div>

    <div class="mt-12 grid items-stretch gap-4 lg:grid-cols-[1fr_auto_1fr_auto_1fr] lg:gap-3">
      <div class="rounded-2xl border border-[#3a3a3a] bg-[#262626] p-5 sm:p-6">
        <h3 class="text-sm font-semibold text-white">Your client</h3>
        <ul class="mt-5 space-y-3">
          {#each CLI_TOOLS as tool (tool.id)}
            <li class="flex items-center gap-3">
              <span class="flex size-9 items-center justify-center rounded-lg bg-white/95 p-1">
                <ProviderIcon
                  src={tool.image}
                  alt=""
                  size={24}
                  class="object-contain max-w-[24px] max-h-[24px]"
                  fallbackText={tool.name.slice(0, 2).toUpperCase()}
                />
              </span>
              <span class="text-sm font-medium text-white/80">{tool.name}</span>
            </li>
          {/each}
        </ul>
      </div>

      <div class="flex items-center justify-center text-[#e56a4a]" aria-hidden="true">
        <span class="material-symbols-outlined text-2xl rotate-90 lg:rotate-0">arrow_forward</span>
      </div>

      <div class="flex flex-col justify-between rounded-2xl border-2 border-[#e56a4a] bg-[#1a1a1a] p-5 shadow-[var(--shadow-soft)] sm:p-6">
        <div class="flex items-center gap-3">
          <span class="flex size-10 items-center justify-center rounded-xl bg-[#e56a4a] text-white">
            <span aria-hidden="true" class="material-symbols-outlined text-[22px]">hub</span>
          </span>
          <div>
            <h3 class="text-base font-bold text-white">9Router</h3>
            <p class="text-xs text-white/50">local gateway</p>
          </div>
        </div>
        <ul class="mt-6 space-y-3 text-sm text-white/70">
          <li class="flex items-start gap-2.5">
            <span aria-hidden="true" class="material-symbols-outlined mt-0.5 text-[16px] text-[#e56a4a]">translate</span>
            <span>Cross-format request and SSE translation</span>
          </li>
          <li class="flex items-start gap-2.5">
            <span aria-hidden="true" class="material-symbols-outlined mt-0.5 text-[16px] text-[#e56a4a]">route</span>
            <span>Combos, account rotation, and failover</span>
          </li>
          <li class="flex items-start gap-2.5">
            <span aria-hidden="true" class="material-symbols-outlined mt-0.5 text-[16px] text-[#e56a4a]">key</span>
            <span>Key allowlists, quotas, and org access</span>
          </li>
        </ul>
      </div>

      <div class="flex items-center justify-center text-[#e56a4a]" aria-hidden="true">
        <span class="material-symbols-outlined text-2xl rotate-90 lg:rotate-0">arrow_forward</span>
      </div>

      <div class="rounded-2xl border border-[#3a3a3a] bg-[#262626] p-5 sm:p-6">
        <h3 class="text-sm font-semibold text-white">Upstream providers</h3>
        <ul class="mt-5 space-y-3">
          {#each PROVIDERS as provider, idx (provider.id)}
            <li
              class={`flex items-center justify-between rounded-lg px-4 py-2.5 text-sm font-bold transition-all ${provider.className} ${
                activeFlow === idx ? "ring-2 ring-[#e56a4a] ring-offset-2 ring-offset-[#262626]" : "opacity-70"
              }`}
            >
              <span>{provider.name}</span>
              {#if activeFlow === idx}
                <span class="text-[11px] font-medium uppercase tracking-wide opacity-80">routing</span>
              {/if}
            </li>
          {/each}
        </ul>
        <p class="mt-5 text-xs leading-relaxed text-white/45">
          Cooldowns and fallback rules keep traffic moving when an upstream account is throttled.
        </p>
      </div>
    </div>
  </div>
</section>
