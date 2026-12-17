<script>
  import { Card } from "$lib/shared/components";

  /**
   * Clickable card for MITM tools — navigates to /dashboard/mitm on click.
   */
  let { tool } = $props();
</script>

<a href="/dashboard/mitm" class="block">
  <Card padding="sm" class="overflow-hidden hover:border-brand-500/50 transition-colors cursor-pointer">
    <div class="flex items-center justify-between">
      <div class="flex items-center gap-3">
        <div class="size-8 flex items-center justify-center shrink-0">
          <img
            src={tool.image}
            alt={tool.name}
            width={32}
            height={32}
            class="size-8 object-contain rounded-lg"
            sizes="32px"
            onerror={(e) => { e.currentTarget.style.display = "none"; }}
            loading="lazy"
            decoding="async"
          />
        </div>
        <div class="min-w-0">
          <div class="flex items-center gap-2">
            <h3 class="font-medium text-sm">{tool.name}</h3>
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-purple-500/10 text-purple-600 dark:text-purple-400 rounded-full">MITM</span>
          </div>
          <p class="text-xs text-text-muted truncate">{tool.description}</p>
        </div>
      </div>
      <span class="material-symbols-outlined text-text-muted text-[20px]">chevron_right</span>
    </div>
  </Card>
</a>
