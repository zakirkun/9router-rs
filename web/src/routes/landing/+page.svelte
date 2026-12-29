<script>
  import Navigation from "./components/Navigation.svelte";
  import HeroSection from "./components/HeroSection.svelte";
  import FlowAnimation from "./components/FlowAnimation.svelte";
  import UsageInsights from "./components/UsageInsights.svelte";
  import LiveModelStatus from "./components/LiveModelStatus.svelte";
  import GetStarted from "./components/GetStarted.svelte";
  import HowItWorks from "./components/HowItWorks.svelte";
  import Features from "./components/Features.svelte";
  import Footer from "./components/Footer.svelte";
</script>

<div class="relative overflow-x-hidden font-sans text-white antialiased selection:bg-[#e56a4a] selection:text-white">
  <div class="pointer-events-none fixed inset-0 z-0 overflow-hidden bg-[#1a1a1a]">
    <div
      class="absolute inset-0 opacity-[0.06]"
      style="background-image: linear-gradient(to right, #e56a4a 1px, transparent 1px), linear-gradient(to bottom, #e56a4a 1px, transparent 1px); background-size: 50px 50px;"
    ></div>
    <div
      class="absolute inset-0"
      style="background: radial-gradient(700px circle at 25% 0%, rgba(229,106,74,0.12), transparent 70%), radial-gradient(600px circle at 75% 33%, rgba(168,85,247,0.10), transparent 70%), radial-gradient(650px circle at 50% 100%, rgba(59,130,246,0.08), transparent 70%);"
    ></div>
    <div
      class="absolute inset-0"
      style="background: radial-gradient(circle at center, transparent 0%, rgba(24, 20, 17, 0.4) 100%);"
    ></div>
  </div>

  <div class="relative z-10">
    <Navigation />

    <main>
      <HeroSection />
      <FlowAnimation />
      <UsageInsights />
      <LiveModelStatus />
      <GetStarted />
      <HowItWorks />
      <Features />

      <section class="relative overflow-hidden px-6 py-32">
        <div class="pointer-events-none absolute inset-0 bg-linear-to-t from-[#e56a4a]/5 to-transparent"></div>
        <div class="relative z-10 mx-auto max-w-4xl text-center">
          <h2 class="mb-6 text-4xl font-semibold text-white md:text-5xl">Ready to simplify your AI infrastructure?</h2>
          <p class="mx-auto mb-10 max-w-2xl text-lg leading-relaxed text-white/60 md:text-xl">
            Keep one endpoint in front of every provider. Open source, self-hosted, and free to start.
          </p>
          <div class="flex flex-col items-center justify-center gap-4 sm:flex-row">
            <a
              href="/dashboard"
              class="flex h-14 w-full items-center justify-center rounded-lg bg-[#e56a4a] px-10 text-lg font-bold text-white shadow-[var(--shadow-soft)] transition-colors hover:bg-[#c24a2f] sm:w-auto"
            >
              Open Dashboard
            </a>
            <a
              href="https://github.com/zakirkun/9router-rs#readme"
              target="_blank"
              rel="noopener noreferrer"
              class="flex h-14 w-full items-center justify-center rounded-lg border border-[#3a3a3a] px-10 text-lg font-bold text-white transition-colors hover:bg-[#262626] sm:w-auto"
            >
              Read Documentation
            </a>
          </div>
        </div>
      </section>
    </main>

    <Footer />
  </div>
</div>
