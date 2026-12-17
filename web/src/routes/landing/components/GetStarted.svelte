<script>
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  const clip = useCopyToClipboard();

  function handleCopy(text) {
    clip.copy(text, "landing");
  }
</script>

<section class="py-24 px-6 bg-[#1a1a1a]">
  <div class="max-w-7xl mx-auto">
    <div class="flex flex-col lg:flex-row gap-16 items-start">
      <!-- Left: Steps -->
      <div class="flex-1">
        <h2 class="text-3xl md:text-4xl font-bold mb-6">Get Started in 30 Seconds</h2>
        <p class="text-white/60 text-lg mb-8">
          Install 9Router, configure your providers via web dashboard, and start routing AI requests.
        </p>

        <div class="flex flex-col gap-6">
          <div class="flex gap-4">
            <div class="flex-none w-8 h-8 rounded-full bg-[#e56a4a]/20 text-[#e56a4a] flex items-center justify-center font-bold">1</div>
            <div>
              <h4 class="font-bold text-lg">Install 9Router</h4>
              <p class="text-sm text-white/50 mt-1">Run npx command to start the server instantly</p>
            </div>
          </div>

          <div class="flex gap-4">
            <div class="flex-none w-8 h-8 rounded-full bg-[#e56a4a]/20 text-[#e56a4a] flex items-center justify-center font-bold">2</div>
            <div>
              <h4 class="font-bold text-lg">Open Dashboard</h4>
              <p class="text-sm text-white/50 mt-1">Configure providers and API keys via web interface</p>
            </div>
          </div>

          <div class="flex gap-4">
            <div class="flex-none w-8 h-8 rounded-full bg-[#e56a4a]/20 text-[#e56a4a] flex items-center justify-center font-bold">3</div>
            <div>
              <h4 class="font-bold text-lg">Route Requests</h4>
              <p class="text-sm text-white/50 mt-1">Point your CLI tools to http://localhost:20128</p>
            </div>
          </div>
        </div>
      </div>

      <!-- Right: Code block -->
      <div class="flex-1 w-full">
        <div class="rounded-xl overflow-hidden bg-[#1e1e1e] border border-[#3a3a3a] shadow-2xl">
          <!-- Terminal header -->
          <div class="flex items-center gap-2 px-4 py-3 bg-[#252526] border-b border-gray-700">
            <div class="w-3 h-3 rounded-full bg-red-500"></div>
            <div class="w-3 h-3 rounded-full bg-yellow-500"></div>
            <div class="w-3 h-3 rounded-full bg-green-500"></div>
            <div class="ml-2 text-xs text-white/50 font-mono">terminal</div>
          </div>

          <!-- Terminal content -->
          <div class="p-6 font-mono text-sm leading-relaxed overflow-x-auto">
            <!-- svelte-ignore a11y_click_events_have_key_events a11y_no_static_element_interactions -->
            <div
              class="flex items-center gap-2 mb-4 group cursor-pointer"
              onclick={() => handleCopy("npx 9router")}
            >
              <span class="text-green-400">$</span>
              <span class="text-white">npx 9router</span>
              <span class="ml-auto text-white/50 text-xs opacity-0 group-hover:opacity-100">
                {clip.copied === "landing" ? "✓ Copied" : "Copy"}
              </span>
            </div>

            <div class="text-white/60 mb-6">
              <span class="text-[#e56a4a]">&gt;</span> Starting 9Router...<br />
              <span class="text-[#e56a4a]">&gt;</span> Server running on <span class="text-blue-400">http://localhost:20128</span><br />
              <span class="text-[#e56a4a]">&gt;</span> Dashboard: <span class="text-blue-400">http://localhost:20128/dashboard</span><br />
              <span class="text-green-400">&gt;</span> Ready to route! ✓
            </div>

            <div class="text-xs text-white/50 mb-2 border-t border-gray-700 pt-4">
              📝 Configure providers in dashboard or use environment variables
            </div>

            <div class="text-white/60 text-xs">
              <span class="text-purple-400">Data Location:</span><br />
              <span class="text-white/50">  macOS/Linux:</span> ~/.9router/db/data.sqlite<br />
              <span class="text-white/50">  Windows:</span> %APPDATA%/9router/db/data.sqlite
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</section>
