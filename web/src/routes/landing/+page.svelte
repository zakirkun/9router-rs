<script>
  import Navigation from "./components/Navigation.svelte";
  import HeroSection from "./components/HeroSection.svelte";
  import FlowAnimation from "./components/FlowAnimation.svelte";
  import HowItWorks from "./components/HowItWorks.svelte";
  import Features from "./components/Features.svelte";
  import LiveModelStatus from "./components/LiveModelStatus.svelte";
  import GetStarted from "./components/GetStarted.svelte";
  import Footer from "./components/Footer.svelte";
</script>

<div class="relative text-white font-sans overflow-x-hidden antialiased selection:bg-[#e56a4a] selection:text-white">
  <!-- Animated Background -->
  <div class="fixed inset-0 z-0 overflow-hidden pointer-events-none bg-[#1a1a1a]">
    <!-- Grid pattern -->
    <div
      class="absolute inset-0 opacity-[0.06]"
      style="background-image: linear-gradient(to right, #e56a4a 1px, transparent 1px), linear-gradient(to bottom, #e56a4a 1px, transparent 1px); background-size: 50px 50px;"
    ></div>

    <!-- Static gradient orbs -->
    <div
      class="absolute inset-0"
      style="background: radial-gradient(700px circle at 25% 0%, rgba(229,106,74,0.12), transparent 70%), radial-gradient(600px circle at 75% 33%, rgba(168,85,247,0.10), transparent 70%), radial-gradient(650px circle at 50% 100%, rgba(59,130,246,0.08), transparent 70%);"
    ></div>

    <!-- Vignette effect -->
    <div
      class="absolute inset-0"
      style="background: radial-gradient(circle at center, transparent 0%, rgba(24, 20, 17, 0.4) 100%);"
    ></div>
  </div>

  <div class="relative z-10">
    <Navigation />

    <main>
      <!-- Hero with Flow Animation -->
      <div class="relative">
        <HeroSection />
        <div class="flex justify-center pb-20">
          <FlowAnimation />
        </div>
      </div>

      <LiveModelStatus />
      <GetStarted />
      <HowItWorks />
      <Features />

      <!-- CTA Section -->
      <section class="py-32 px-6 relative overflow-hidden">
        <div class="absolute inset-0 bg-linear-to-t from-[#e56a4a]/5 to-transparent pointer-events-none"></div>
        <div class="max-w-4xl mx-auto text-center relative z-10">
          <h2 class="text-4xl md:text-5xl font-semibold mb-6">Ready to Simplify Your AI Infrastructure?</h2>
          <p class="text-xl text-white/60 mb-10 max-w-2xl mx-auto">
            Join developers who are streamlining their AI integrations with 9Router. Open source and free to start.
          </p>
          <div class="flex flex-col sm:flex-row items-center justify-center gap-4">
            <button
              type="button"
              onclick={() => window.location.assign("/dashboard")}
              class="w-full sm:w-auto h-14 px-10 rounded-lg bg-[#e56a4a] hover:bg-[#c24a2f] text-white text-lg font-bold transition-all shadow-[var(--shadow-soft)]"
            >
              Start Free
            </button>
            <button
              type="button"
              onclick={() => window.open("https://github.com/decolua/9router#readme", "_blank")}
              class="w-full sm:w-auto h-14 px-10 rounded-lg border border-[#3a3a3a] hover:bg-[#262626] text-white text-lg font-bold transition-all"
            >
              Read Documentation
            </button>
          </div>
        </div>
      </section>
    </main>

    <Footer />
  </div>
</div>

<style>
  @keyframes -global-float {
    0%, 100% {
      transform: translateY(0);
    }
    50% {
      transform: translateY(-10px);
    }
  }
  @keyframes -global-dash {
    to {
      stroke-dashoffset: -20;
    }
  }
</style>
