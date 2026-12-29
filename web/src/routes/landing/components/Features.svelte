<script>
  const FEATURES = [
    {
      icon: "link",
      title: "Unified endpoint",
      desc: "Reach OpenAI, Anthropic, Gemini, and other providers through one standard API URL.",
      colors: {
        iconBg: "bg-blue-500/10",
        iconText: "text-blue-500",
      },
    },
    {
      icon: "translate",
      title: "Protocol translation",
      desc: "Translate requests and streaming SSE responses between OpenAI, Claude, Gemini, and Responses formats.",
      colors: {
        iconBg: "bg-orange-500/10",
        iconText: "text-orange-500",
      },
    },
    {
      icon: "shield_with_heart",
      title: "Combo fallback",
      desc: "Use fallback, round-robin, smart, or fusion combos to keep requests moving when an account fails.",
      colors: {
        iconBg: "bg-rose-500/10",
        iconText: "text-rose-500",
      },
    },
    {
      icon: "monitoring",
      title: "Usage tracking",
      desc: "Track requests, tokens, and USD cost overall, per API key, and per organization.",
      colors: {
        iconBg: "bg-purple-500/10",
        iconText: "text-purple-500",
      },
    },
    {
      icon: "key",
      title: "Keys & organizations",
      desc: "Manage API keys with model allowlists, token or USD limits, expiry, disable controls, and org grouping.",
      colors: {
        iconBg: "bg-amber-500/10",
        iconText: "text-amber-500",
      },
    },
    {
      icon: "route",
      title: "Proxies & relays",
      desc: "Route outbound traffic through per-connection proxies, named proxy pools, or serverless relay pools.",
      colors: {
        iconBg: "bg-sky-500/10",
        iconText: "text-sky-500",
      },
    },
    {
      icon: "terminal",
      title: "CLI tools",
      desc: "Works with Claude Code, OpenAI Codex, Cline, Cursor, and other CLI clients.",
      colors: {
        iconBg: "bg-emerald-500/10",
        iconText: "text-emerald-500",
      },
    },
    {
      icon: "dashboard",
      title: "Dashboard",
      desc: "Configure providers, keys, combos, and live traffic from the embedded web dashboard.",
      colors: {
        iconBg: "bg-fuchsia-500/10",
        iconText: "text-fuchsia-500",
      },
    },
  ];
</script>

<section id="features" class="px-6 py-24">
  <div class="mx-auto max-w-7xl">
    <div class="max-w-2xl">
      <h2 class="text-3xl font-bold text-white md:text-4xl">Built for everyday AI routing</h2>
      <p class="mt-4 text-base leading-relaxed text-white/60 md:text-lg">
        Everything needed to connect providers, control access, and follow usage from one binary.
      </p>
    </div>

    <div class="mt-12 grid gap-px overflow-hidden rounded-2xl border border-[#3a3a3a] bg-[#3a3a3a] sm:grid-cols-2 lg:grid-cols-4">
      {#each FEATURES as feature (feature.title)}
        <article class="bg-[#1a1a1a] p-6 transition-colors hover:bg-[#262626]">
          <div class={`flex size-10 items-center justify-center rounded-lg ${feature.colors.iconBg} ${feature.colors.iconText}`}>
            <span aria-hidden="true" class="material-symbols-outlined">{feature.icon}</span>
          </div>
          <h3 class="mt-5 text-lg font-bold text-white">{feature.title}</h3>
          <p class="mt-2 text-sm leading-relaxed text-white/60">{feature.desc}</p>
        </article>
      {/each}
    </div>
  </div>
</section>
