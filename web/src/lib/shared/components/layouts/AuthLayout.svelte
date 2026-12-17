<script>
  import ThemeToggle from "../ThemeToggle.svelte";

  let { children } = $props();
</script>

<div class="min-h-screen flex flex-col relative bg-bg lg-stage transition-colors duration-500 overflow-x-hidden selection:bg-primary/20 selection:text-primary">
  <!-- Theme toggle -->
  <div class="absolute top-6 right-6 z-20">
    <ThemeToggle variant="card" />
  </div>

  <!-- Content -->
  <main class="flex-1 flex flex-col items-center justify-center p-4 sm:p-6 z-10 w-full h-full">
    {@render children?.()}
  </main>
</div>
