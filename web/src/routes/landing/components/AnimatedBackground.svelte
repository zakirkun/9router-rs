<!-- Animated Background -->
<div class="fixed inset-0 -z-10 overflow-hidden pointer-events-none">
  <!-- Grid pattern -->
  <div
    class="absolute inset-0 opacity-[0.08]"
    style="background-image: linear-gradient(to right, #e56a4a 1px, transparent 1px), linear-gradient(to bottom, #e56a4a 1px, transparent 1px); background-size: 50px 50px;"
  ></div>

  <!-- Animated gradient orbs -->
  <div class="absolute -top-20 left-1/4 w-[600px] h-[600px] bg-[#e56a4a]/20 rounded-full blur-[120px] animate-blob"></div>
  <div class="absolute top-1/3 -right-20 w-[500px] h-[500px] bg-purple-500/15 rounded-full blur-[120px] animate-blob-delayed-1"></div>
  <div class="absolute -bottom-20 left-1/2 w-[550px] h-[550px] bg-blue-500/12 rounded-full blur-[120px] animate-blob-delayed-2"></div>

  <!-- Vignette effect -->
  <div
    class="absolute inset-0"
    style="background: radial-gradient(circle at center, transparent 0%, rgba(24, 20, 17, 0.4) 100%);"
  ></div>
</div>

<style>
  @keyframes -global-blob {
    0%, 100% {
      transform: translate(0, 0) scale(1);
    }
    33% {
      transform: translate(30px, -50px) scale(1.1);
    }
    66% {
      transform: translate(-20px, 20px) scale(0.9);
    }
  }
  :global(.animate-blob) {
    animation: blob 20s ease-in-out infinite;
  }
  :global(.animate-blob-delayed-1) {
    animation: blob 22s ease-in-out 2s infinite;
  }
  :global(.animate-blob-delayed-2) {
    animation: blob 25s ease-in-out 4s infinite;
  }
</style>
