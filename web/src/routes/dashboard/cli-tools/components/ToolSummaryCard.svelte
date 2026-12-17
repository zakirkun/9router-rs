<script>
  import { Card } from "$lib/shared/components";

  // Derive simple connected/configured/not-installed status from API payload
  function getStatus(status, tool) {
    if (tool?.configType === "guide") return { label: "Guide", cls: "bg-blue-500/10 text-blue-600 dark:text-blue-400" };
    if (!status) return { label: "Unknown", cls: "bg-gray-500/10 text-gray-500" };
    if (!status.installed) return { label: "Not installed", cls: "bg-gray-500/10 text-gray-500" };
    if (status.has9Router) return { label: "Connected", cls: "bg-green-500/10 text-green-600 dark:text-green-400" };
    return { label: "Not configured", cls: "bg-yellow-500/10 text-yellow-600 dark:text-yellow-400" };
  }

  let { toolId, tool, status } = $props();

  const s = $derived(getStatus(status, tool));
</script>

<a href={`/dashboard/cli-tools/${toolId}`} class="block">
  <Card padding="sm" class="h-full overflow-hidden hover:border-brand-500/50 transition-colors cursor-pointer">
    <div class="flex h-full flex-col gap-2">
      <div class="flex items-center gap-3">
        <div class="size-8 flex items-center justify-center shrink-0">
          {#if tool.image}
            <img src={tool.image} alt={tool.name} width={32} height={32} class="size-8 object-contain rounded-lg" sizes="32px" onerror={(e) => { e.currentTarget.style.display = "none"; }} loading="lazy" decoding="async" />
          {:else if tool.icon}
            <span class="material-symbols-outlined text-[28px]" style:color={tool.color}>{tool.icon}</span>
          {/if}
        </div>
        <div class="min-w-0 flex-1">
          <h3 class="font-medium text-sm truncate">{tool.name}</h3>
          <span class={`inline-block mt-1 px-1.5 py-0.5 text-[10px] font-medium rounded-full ${s.cls}`}>{s.label}</span>
        </div>
        <span class="material-symbols-outlined text-text-muted text-[18px] shrink-0">chevron_right</span>
      </div>
    </div>
  </Card>
</a>
