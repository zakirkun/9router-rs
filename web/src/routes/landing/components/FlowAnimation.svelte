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
    {
      id: "openai",
      name: "OpenAI",
      color: "bg-emerald-500",
      textColor: "text-white",
    },
    {
      id: "anthropic",
      name: "Anthropic",
      color: "bg-orange-400",
      textColor: "text-white",
    },
    {
      id: "gemini",
      name: "Gemini",
      color: "bg-blue-500",
      textColor: "text-white",
    },
    {
      id: "github",
      name: "GitHub Copilot",
      color: "bg-gray-700",
      textColor: "text-white",
    },
  ];

  let activeFlow = $state(0);

  onMount(() => {
    const interval = setInterval(() => {
      activeFlow = (activeFlow + 1) % PROVIDERS.length;
    }, 2000);
    return () => clearInterval(interval);
  });
</script>

<div class="mt-16 w-full max-w-4xl relative h-[360px] hidden md:flex items-center justify-center animate-[float_6s_ease-in-out_infinite]">
  <!-- 9Router Hub - Center -->
  <div class="relative z-20 w-32 h-32 rounded-full bg-[#262626] border-2 border-[#e56a4a] shadow-[var(--shadow-soft)] flex flex-col items-center justify-center gap-1 group cursor-pointer hover:scale-105 transition-transform duration-500">
    <span class="material-symbols-outlined text-4xl text-[#e56a4a]">
      hub
    </span>
    <span class="text-xs font-bold text-white tracking-widest uppercase">
      9Router
    </span>
    <div class="absolute inset-0 rounded-full border border-[#e56a4a]/30 animate-ping opacity-20"></div>
  </div>

  <!-- CLI Tools - Left side -->
  <div class="absolute left-0 top-1/2 -translate-y-1/2 flex flex-col gap-7">
    {#each CLI_TOOLS as tool (tool.id)}
      <div class="flex items-center gap-3 opacity-70 hover:opacity-100 transition-opacity group">
        <div class="w-16 h-16 rounded-2xl bg-[#262626] border border-[#3a3a3a] flex items-center justify-center overflow-hidden p-2 hover:border-[#e56a4a]/50 transition-all hover:scale-105">
          <ProviderIcon
            src={tool.image}
            alt={tool.name}
            size={48}
            className="object-contain rounded-xl max-w-[48px] max-h-[48px]"
            fallbackText={tool.name.slice(0, 2).toUpperCase()}
          />
        </div>
      </div>
    {/each}
  </div>

  <!-- SVG Lines from CLI to 9Router -->
  <svg
    class="absolute inset-0 w-full h-full z-10 pointer-events-none stroke-yellow-700"
    xmlns="http://www.w3.org/2000/svg"
  >
    <path
      class="animate-[dash_2s_linear_infinite]"
      d="M 60 50 C 250 70, 250 180, 360 180"
      fill="none"
      stroke-dasharray="5,5"
      stroke-width="2"
    ></path>
    <path
      class="animate-[dash_2s_linear_infinite]"
      d="M 60 140 C 250 140, 250 180, 360 180"
      fill="none"
      stroke-dasharray="5,5"
      stroke-width="2"
    ></path>
    <path
      class="animate-[dash_2s_linear_infinite]"
      d="M 60 210 C 250 210, 250 180, 360 180"
      fill="none"
      stroke-dasharray="5,5"
      stroke-width="2"
    ></path>
    <path
      class="animate-[dash_2s_linear_infinite]"
      d="M 60 300 C 250 280, 250 180, 360 180"
      fill="none"
      stroke-dasharray="5,5"
      stroke-width="2"
    ></path>
  </svg>

  <!-- SVG Lines from 9Router to Providers -->
  <svg
    class="absolute inset-0 w-full h-full z-10 pointer-events-none"
    xmlns="http://www.w3.org/2000/svg"
  >
    <path
      d="M 440 180 C 550 180, 550 50, 740 50"
      fill="none"
      stroke={activeFlow === 0 ? "#e56a4a" : "rgb(75, 85, 99)"}
      stroke-width={activeFlow === 0 ? "3" : "2"}
      class={activeFlow === 0 ? "animate-pulse" : ""}
    ></path>
    <path
      d="M 440 180 C 550 180, 550 130, 740 130"
      fill="none"
      stroke={activeFlow === 1 ? "#e56a4a" : "rgb(75, 85, 99)"}
      stroke-width={activeFlow === 1 ? "3" : "2"}
      class={activeFlow === 1 ? "animate-pulse" : ""}
    ></path>
    <path
      d="M 440 180 C 550 180, 550 230, 740 230"
      fill="none"
      stroke={activeFlow === 2 ? "#e56a4a" : "rgb(75, 85, 99)"}
      stroke-width={activeFlow === 2 ? "3" : "2"}
      class={activeFlow === 2 ? "animate-pulse" : ""}
    ></path>
    <path
      d="M 440 180 C 550 180, 550 310, 740 310"
      fill="none"
      stroke={activeFlow === 3 ? "#e56a4a" : "rgb(75, 85, 99)"}
      stroke-width={activeFlow === 3 ? "3" : "2"}
      class={activeFlow === 3 ? "animate-pulse" : ""}
    ></path>
  </svg>

  <!-- AI Providers - Right side -->
  <div class="absolute right-0 top-0 bottom-0 flex flex-col justify-between py-6">
    {#each PROVIDERS as provider, idx (provider.id)}
      <div
        class={`px-4 py-2 rounded-lg ${provider.color} ${provider.textColor} flex items-center justify-center font-bold text-xs shadow-lg hover:scale-110 transition-all cursor-help min-w-[140px] ${
          activeFlow === idx ? "ring-4 ring-[#e56a4a]/50 scale-110" : ""
        }`}
        title={provider.name}
      >
        {provider.name}
      </div>
    {/each}
  </div>

  <!-- Mobile fallback -->
  <div class="md:hidden mt-8 w-full p-4 rounded-lg bg-[#262626] border border-[#3a3a3a]">
    <p class="text-sm text-center text-white/60">
      Interactive diagram visible on desktop
    </p>
  </div>
</div>
