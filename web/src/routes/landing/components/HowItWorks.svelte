<script>
  const STEPS = [
    {
      icon: "terminal",
      title: "CLI & SDKs",
      text: "Your requests start from your favorite tools or an OpenAI-compatible SDK. Change the base URL and keep the rest of your setup.",
    },
    {
      icon: "hub",
      title: "9Router hub",
      text: "The gateway resolves the model, checks provider health, enforces key limits, and applies combo and fallback rules before routing.",
    },
    {
      icon: "lan",
      title: "AI providers",
      text: "The request is translated to the upstream format and streamed back in your client's protocol - without changing your application.",
    },
  ];
</script>

<section id="how-it-works" class="border-y border-[#3a3a3a] bg-[#262626]/30 px-6 py-24">
  <div class="mx-auto max-w-7xl">
    <div class="max-w-2xl">
      <h2 class="text-3xl font-bold text-white md:text-4xl">How 9Router works</h2>
      <p class="mt-4 text-base leading-relaxed text-white/60 md:text-lg">
        One request path from your application to the provider that serves it.
      </p>
    </div>

    <div class="mt-12 grid overflow-hidden rounded-2xl border border-[#3a3a3a] bg-[#1a1a1a] md:grid-cols-3">
      {#each STEPS as step, idx (step.title)}
        <div class={`p-7 sm:p-8 ${idx < STEPS.length - 1 ? "border-b border-[#3a3a3a] md:border-b-0 md:border-r" : ""}`}>
          <span
            class={`flex size-11 items-center justify-center rounded-xl border ${
              idx === 1
                ? "border-[#e56a4a] bg-[#e56a4a]/10 text-[#e56a4a]"
                : "border-[#3a3a3a] bg-[#262626] text-white/70"
            }`}
          >
            <span aria-hidden="true" class="material-symbols-outlined text-[22px]">{step.icon}</span>
          </span>
          <h3 class={`mt-6 text-xl font-bold ${idx === 1 ? "text-[#e56a4a]" : "text-white"}`}>
            {step.title}
          </h3>
          <p class="mt-2.5 text-sm leading-relaxed text-white/60">{step.text}</p>
        </div>
      {/each}
    </div>
  </div>
</section>
