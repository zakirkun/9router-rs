<script>
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  const clip = useCopyToClipboard(1600);
  const installUnix =
    "curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh | sh";
  const installWindows =
    "irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1 | iex";

  const STEPS = [
    {
      title: "Install 9router.rs",
      text: "Use the one-line installer for Linux, macOS, or Windows. Prebuilt binaries are checksum-verified.",
    },
    {
      title: "Open the dashboard",
      text: "Connect provider accounts, create API keys, and optionally group keys into organizations.",
    },
    {
      title: "Point your tools",
      text: "Set your SDK or CLI base URL to this gateway and use any supported model or combo.",
    },
  ];
</script>

<section id="quickstart" class="px-6 py-24">
  <div class="mx-auto grid max-w-7xl gap-14 lg:grid-cols-[0.9fr_1.1fr] lg:gap-20">
    <div>
      <h2 class="text-3xl font-bold text-white md:text-4xl">Get started in 30 seconds</h2>
      <p class="mt-4 max-w-lg text-base leading-relaxed text-white/60 md:text-lg">
        Install 9Router, configure your providers in the web dashboard, and start routing requests.
      </p>

      <ol class="mt-9 space-y-6">
        {#each STEPS as step, idx (step.title)}
          <li class="flex gap-4">
            <span class="flex size-8 shrink-0 items-center justify-center rounded-full bg-[#e56a4a]/20 text-sm font-bold text-[#e56a4a]">
              {idx + 1}
            </span>
            <div>
              <h3 class="text-lg font-bold text-white">{step.title}</h3>
              <p class="mt-1 text-sm leading-relaxed text-white/55">{step.text}</p>
            </div>
          </li>
        {/each}
      </ol>
    </div>

    <div class="w-full">
      <div class="overflow-hidden rounded-2xl border border-[#3a3a3a] bg-[#1e1e1e] shadow-[var(--shadow-soft)]">
        <div class="flex items-center gap-2 border-b border-[#3a3a3a] bg-[#252526] px-4 py-3">
          <span aria-hidden="true" class="size-3 rounded-full bg-red-500"></span>
          <span aria-hidden="true" class="size-3 rounded-full bg-yellow-500"></span>
          <span aria-hidden="true" class="size-3 rounded-full bg-green-500"></span>
          <span class="ml-2 font-mono text-xs text-white/50">terminal</span>
        </div>

        <div class="space-y-6 overflow-x-auto p-6 font-mono text-sm leading-relaxed">
          <div>
            <div class="mb-2 text-xs text-white/40">Linux · macOS · WSL</div>
            <div class="flex items-center gap-2">
              <span class="text-green-400">$</span>
              <code class="whitespace-nowrap text-white">{installUnix}</code>
              <button
                type="button"
                onclick={() => clip.copy(installUnix, "install-unix")}
                class="ml-auto shrink-0 rounded border border-[#3a3a3a] px-2 py-1 text-[11px] text-white/60 transition-colors hover:bg-[#262626] hover:text-white"
              >
                {clip.copied === "install-unix" ? "Copied" : "Copy"}
              </button>
            </div>
          </div>

          <div class="border-t border-[#3a3a3a] pt-5">
            <div class="mb-2 text-xs text-white/40">Windows PowerShell</div>
            <div class="flex items-center gap-2">
              <span class="text-green-400">&gt;</span>
              <code class="whitespace-nowrap text-white">{installWindows}</code>
              <button
                type="button"
                onclick={() => clip.copy(installWindows, "install-win")}
                class="ml-auto shrink-0 rounded border border-[#3a3a3a] px-2 py-1 text-[11px] text-white/60 transition-colors hover:bg-[#262626] hover:text-white"
              >
                {clip.copied === "install-win" ? "Copied" : "Copy"}
              </button>
            </div>
          </div>

          <div class="border-t border-[#3a3a3a] pt-5">
            <div class="flex items-center gap-2">
              <span class="text-green-400">$</span>
              <code class="text-white">9router.rs</code>
              <button
                type="button"
                onclick={() => clip.copy("9router.rs", "start-cmd")}
                class="ml-auto shrink-0 rounded border border-[#3a3a3a] px-2 py-1 text-[11px] text-white/60 transition-colors hover:bg-[#262626] hover:text-white"
              >
                {clip.copied === "start-cmd" ? "Copied" : "Copy"}
              </button>
            </div>
            <div class="mt-4 space-y-1 text-white/55">
              <div><span class="text-[#e56a4a]">&gt;</span> Server running on <span class="text-blue-400">http://localhost:20128</span></div>
              <div><span class="text-[#e56a4a]">&gt;</span> Dashboard: <span class="text-blue-400">http://localhost:20128/dashboard</span></div>
              <div><span class="text-green-400">&gt;</span> Ready to route.</div>
            </div>
          </div>

          <div class="border-t border-[#3a3a3a] pt-5 text-xs leading-relaxed text-white/45">
            Data location: macOS/Linux <code class="text-white/65">~/.9router/db/data.sqlite</code> · Windows
            <code class="text-white/65">%APPDATA%/9router/db/data.sqlite</code>
          </div>
        </div>
      </div>
    </div>
  </div>
</section>
