<script>
  let mobileMenuOpen = $state(false);

  const LINKS = [
    { href: "#usage", label: "Usage" },
    { href: "/status", label: "Model Status" },
    { href: "#features", label: "Features" },
    { href: "#how-it-works", label: "How it Works" },
    { href: "https://github.com/zakirkun/9router-rs#readme", label: "Docs", external: true },
  ];
</script>

<nav class="fixed top-0 z-50 w-full border-b border-[#3a3a3a] bg-[#1a1a1a]/95 backdrop-blur">
  <div class="mx-auto flex h-16 max-w-7xl items-center justify-between px-6">
    <a
      href="/landing"
      class="flex items-center gap-3"
      aria-label="9Router landing page"
    >
      <span class="flex size-8 items-center justify-center rounded bg-linear-to-br from-brand-500 to-brand-700 text-white">
        <span aria-hidden="true" class="material-symbols-outlined text-[20px]">hub</span>
      </span>
      <span class="text-xl font-bold tracking-tight text-white">9Router</span>
    </a>

    <div class="hidden items-center gap-8 md:flex">
      {#each LINKS as link (link.href)}
        <a
          class="text-sm font-medium text-white/70 transition-colors hover:text-white"
          href={link.href}
          target={link.external ? "_blank" : undefined}
          rel={link.external ? "noopener noreferrer" : undefined}
        >
          {link.label}
        </a>
      {/each}
      <a
        class="flex items-center gap-1 text-sm font-medium text-white/70 transition-colors hover:text-white"
        href="https://github.com/zakirkun/9router-rs"
        target="_blank"
        rel="noopener noreferrer"
      >
        <span>GitHub</span>
        <span aria-hidden="true" class="material-symbols-outlined text-[14px]">open_in_new</span>
      </a>
    </div>

    <div class="flex items-center gap-4">
      <a
        href="/dashboard"
        class="hidden h-9 items-center justify-center rounded-lg bg-[#e56a4a] px-4 text-sm font-bold text-white shadow-[var(--shadow-soft)] transition-colors hover:bg-[#c24a2f] sm:flex"
      >
        Open Dashboard
      </a>
      <button
        type="button"
        class="p-2 text-white md:hidden -mr-2"
        aria-label={mobileMenuOpen ? "Close navigation" : "Open navigation"}
        aria-expanded={mobileMenuOpen}
        aria-controls="landing-mobile-menu"
        onclick={() => (mobileMenuOpen = !mobileMenuOpen)}
      >
        <span aria-hidden="true" class="material-symbols-outlined">{mobileMenuOpen ? "close" : "menu"}</span>
      </button>
    </div>
  </div>

  {#if mobileMenuOpen}
    <div id="landing-mobile-menu" class="border-t border-[#3a3a3a] bg-[#1a1a1a] md:hidden">
      <div class="flex flex-col gap-4 p-6">
        {#each LINKS as link (link.href)}
          <a
            class="text-sm font-medium text-white/70 transition-colors hover:text-white"
            href={link.href}
            target={link.external ? "_blank" : undefined}
            rel={link.external ? "noopener noreferrer" : undefined}
            onclick={() => (mobileMenuOpen = false)}
          >
            {link.label}
          </a>
        {/each}
        <a
          class="text-sm font-medium text-white/70 transition-colors hover:text-white"
          href="https://github.com/zakirkun/9router-rs"
          target="_blank"
          rel="noopener noreferrer"
          onclick={() => (mobileMenuOpen = false)}
        >
          GitHub
        </a>
        <a
          href="/dashboard"
          class="flex h-10 items-center justify-center rounded-lg bg-[#e56a4a] text-sm font-bold text-white transition-colors hover:bg-[#c24a2f]"
        >
          Open Dashboard
        </a>
      </div>
    </div>
  {/if}
</nav>
