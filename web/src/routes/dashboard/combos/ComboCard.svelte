<script>
  import { Card, ModelSelectModal, CapacityBadges, Select, Badge, SmartPolicyModal } from "$lib/shared/components";
  import { aggregateComboCapabilities } from "open-sse/providers/capabilities.js";
  import { resolveProviderId, AI_PROVIDERS } from "$lib/shared/constants/providers";
  import { translate } from "$lib/i18n/runtime";

  const STRATEGY_OPTIONS = [
    { value: "fallback", label: "Fallback — try in order" },
    { value: "round-robin", label: "Round Robin — rotate" },
    { value: "smart", label: "Smart Router — System One" },
    { value: "fusion", label: "Fusion — panel + judge" },
  ];

  const fmtK = (n) => {
    if (!n) return "?";
    if (n >= 1000000) {
      const m = n / 1000000;
      return `${Number.isInteger(m) ? m : m.toFixed(1)}M`;
    }
    return `${Math.round(n / 1000)}k`;
  };

  function getPolicyBadgeLabel(strategy = {}) {
    const policy = strategy.smartPolicy || (strategy.sessionSticky === false ? "per-turn" : "smart");
    if (policy === "strict") return "Strict Lock";
    if (policy === "per-turn") return "Per-Turn";
    if (policy === "custom") {
      const raw = strategy.confidenceThreshold;
      const pct = Math.round((raw || 0.8) * (raw && raw <= 1 ? 100 : 1));
      return `${translate("Custom")} (≥${pct || 80}%)`;
    }
    return "Smart (≥80%)";
  }

  function getRouterModelStatus(routerModel, activeProviders) {
    const effectiveModel =
      typeof routerModel === "string" && routerModel.trim()
        ? routerModel.trim()
        : "oc/jev-1.13-free";
    const slashIdx = effectiveModel.indexOf("/");
    const prefix = slashIdx !== -1 ? effectiveModel.slice(0, slashIdx) : effectiveModel;
    const providerId = resolveProviderId(prefix);
    const providerDef = AI_PROVIDERS[providerId];
    const isNoAuth = !!providerDef?.noAuth;

    if (isNoAuth) {
      return { ready: true, label: "Ready (Free)", providerId };
    }

    const isConnected = (activeProviders || []).some((c) => c.provider === providerId && c.isActive !== false);
    if (isConnected) {
      return { ready: true, label: "Connected", providerId };
    }

    return { ready: false, label: "Not configured", providerId };
  }

  let {
    combo,
    getCaps,
    comboByName = {},
    activeProviders = [],
    copied = null,
    onCopy,
    onEdit,
    onDelete,
    strategy = {},
    onSetStrategy,
    selected = false,
    onToggleSelect,
  } = $props();

  let showJudgeSelect = $state(false);
  let showRouterSelect = $state(false);
  let showPolicyModal = $state(false);

  let current = $derived(strategy.fallbackStrategy || "fallback");
  let judge = $derived(strategy.judgeModel || "");
  let routerModel = $derived(strategy.routerModel || "");
  let isFusion = $derived(current === "fusion");
  let isSmart = $derived(current === "smart");
  let comboCaps = $derived(aggregateComboCapabilities(combo.models, comboByName, getCaps));
  let routerStatus = $derived(isSmart ? getRouterModelStatus(routerModel, activeProviders) : null);
  let policyLabel = $derived(isSmart ? getPolicyBadgeLabel(strategy) : "");
</script>

<Card padding="sm" class={`group ${selected ? "ring-1 ring-primary/40 bg-primary/[0.03]" : ""}`}>
  <div class="flex min-w-0 flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
    <div class="flex min-w-0 flex-1 items-start gap-3 sm:items-center">
      <label class="flex shrink-0 items-center pt-1 sm:pt-0 cursor-pointer" title="Select combo">
        <input
          type="checkbox"
          checked={selected}
          onchange={onToggleSelect}
          onclick={(e) => e.stopPropagation()}
          class="h-4 w-4 rounded border-gray-300 text-primary focus:ring-primary"
          aria-label={`${translate("Select")} ${combo.name}`}
        />
      </label>
      <div class="size-8 rounded-lg bg-primary/10 flex items-center justify-center shrink-0">
        <span class="material-symbols-outlined text-primary text-[18px]">layers</span>
      </div>
      <div class="min-w-0 flex-1">
        <code class="block truncate font-mono text-sm font-medium">{combo.name}</code>
        <div class="mt-1 flex min-w-0 flex-wrap items-center gap-1">
          {#if combo.models.length === 0}
            <span class="text-xs text-text-muted italic">No models</span>
          {:else}
            {#each combo.models.slice(0, 3) as model, index (index)}
              <code class="inline-flex items-center gap-1 rounded bg-black/5 px-1.5 py-0.5 font-mono text-xs text-text-muted dark:bg-white/5">
                <span>{model}</span>
                <CapacityBadges
                  caps={comboByName[model]
                    ? aggregateComboCapabilities(comboByName[model], comboByName, getCaps)
                    : getCaps?.(model)}
                />
              </code>
            {/each}
          {/if}
          {#if combo.models.length > 3}
            <span class="text-[10px] text-text-muted">+{combo.models.length - 3} {translate("more")}</span>
          {/if}
        </div>
        {#if comboCaps}
          <div class="mt-1 flex items-center gap-2 text-[10px] text-text-muted">
            <span>ctx {fmtK(comboCaps.contextWindow)}</span>
            <span class="opacity-40">·</span>
            <span>max {fmtK(comboCaps.maxOutput)}</span>
          </div>
        {/if}

        {#if isFusion}
          <div class="mt-2 flex min-w-0 flex-wrap items-center gap-1.5">
            <span class="text-[11px] font-medium text-text-muted">Judge</span>
            <button
              type="button"
              onclick={() => (showJudgeSelect = true)}
              class="inline-flex max-w-full items-center gap-1 rounded border border-dashed border-primary/40 px-1.5 py-0.5 font-mono text-[11px] text-primary hover:border-primary hover:bg-primary/5 transition-colors"
              title="Pick the model that fuses panel answers"
            >
              <span class="material-symbols-outlined text-[13px]">gavel</span>
              <span class="truncate">{judge || `${translate("Auto")} — ${combo.models[0] || translate("first model")}`}</span>
            </button>
            {#if judge}
              <button
                type="button"
                onclick={() => onSetStrategy?.({ judgeModel: "" })}
                class="p-0.5 rounded text-text-muted hover:text-red-500 hover:bg-red-500/10 transition-colors"
                title="Reset judge to Auto"
              >
                <span class="material-symbols-outlined text-[13px]">close</span>
              </button>
            {/if}
          </div>
        {/if}

        {#if isSmart && routerStatus}
          <div class="mt-2 flex min-w-0 flex-wrap items-center gap-1.5">
            <span class="text-[11px] font-medium text-text-muted">Router</span>
            <button
              type="button"
              onclick={() => (showRouterSelect = true)}
              class="inline-flex max-w-full items-center gap-1 rounded border border-dashed border-primary/40 px-1.5 py-0.5 font-mono text-[11px] text-primary hover:border-primary hover:bg-primary/5 transition-colors"
              title="Pick the System One model that decides model routing"
            >
              <span class="material-symbols-outlined text-[13px]">psychology</span>
              <span class="truncate">{routerModel || `${translate("Auto")} — oc/jev-1.13-free`}</span>
            </button>
            {#if routerStatus.ready}
              <Badge variant="success" size="sm" dot>{routerStatus.label}</Badge>
            {:else}
              <span class="inline-flex items-center gap-1">
                <Badge variant="error" size="sm" dot>{routerStatus.label}</Badge>
                <a
                  href={`/dashboard/media-providers/systemone/${routerStatus.providerId}`}
                  class="text-[10px] text-primary hover:underline font-medium"
                  title="Configure in Media Providers"
                >
                  Configure
                </a>
              </span>
            {/if}
            <button
              type="button"
              onclick={() => (showPolicyModal = true)}
              class="inline-flex items-center gap-1 rounded border border-border/70 bg-black/[0.02] dark:bg-white/[0.02] px-2 py-0.5 text-[11px] text-text-main hover:border-primary/50 hover:bg-primary/5 transition-colors"
              title="Configure routing policy and prompt cache retention"
            >
              <span class="material-symbols-outlined text-[13px] text-text-muted">tune</span>
              <span class="font-medium">{policyLabel}</span>
            </button>
            {#if routerModel}
              <button
                type="button"
                onclick={() => onSetStrategy?.({ routerModel: "" })}
                class="p-0.5 rounded text-text-muted hover:text-red-500 hover:bg-red-500/10 transition-colors"
                title="Reset router to Auto"
              >
                <span class="material-symbols-outlined text-[13px]">close</span>
              </button>
            {/if}
          </div>
        {/if}
      </div>
    </div>

    <!-- Actions -->
    <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center sm:gap-3 sm:shrink-0">
      <div class="w-full sm:w-[200px]">
        <Select
          options={STRATEGY_OPTIONS}
          value={current}
          onChange={(e) => onSetStrategy?.({ fallbackStrategy: e.target.value })}
          selectClassName="py-1.5 text-xs"
        />
      </div>

      <div class="grid grid-cols-3 gap-1 sm:flex">
        <button
          type="button"
          onclick={(e) => {
            e.stopPropagation();
            onCopy?.(combo.name, `combo-${combo.id}`);
          }}
          class="flex flex-col items-center rounded px-2 py-1 text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
          title="Copy combo name"
        >
          <span class="material-symbols-outlined text-[18px]">
            {copied === `combo-${combo.id}` ? "check" : "content_copy"}
          </span>
          <span class="text-[10px] leading-tight">Copy</span>
        </button>
        <button
          type="button"
          onclick={onEdit}
          class="flex flex-col items-center rounded px-2 py-1 text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
          title="Edit"
        >
          <span class="material-symbols-outlined text-[18px]">edit</span>
          <span class="text-[10px] leading-tight">Edit</span>
        </button>
        <button
          type="button"
          onclick={onDelete}
          class="flex flex-col items-center rounded px-2 py-1 text-red-500 transition-colors hover:bg-red-500/10"
          title="Delete"
        >
          <span class="material-symbols-outlined text-[18px]">delete</span>
          <span class="text-[10px] leading-tight">Delete</span>
        </button>
      </div>
    </div>
  </div>

  {#if showJudgeSelect}
    <ModelSelectModal
      isOpen={showJudgeSelect}
      onClose={() => (showJudgeSelect = false)}
      onSelect={(m) => {
        onSetStrategy?.({ judgeModel: m?.value || "" });
        showJudgeSelect = false;
      }}
      {activeProviders}
      title="Select Judge Model"
      addedModelValues={judge ? [judge] : []}
      closeOnSelect={true}
    />
  {/if}

  {#if showRouterSelect}
    <ModelSelectModal
      isOpen={showRouterSelect}
      onClose={() => (showRouterSelect = false)}
      onSelect={(m) => {
        onSetStrategy?.({ routerModel: m?.value || "" });
        showRouterSelect = false;
      }}
      {activeProviders}
      title="Select System One Router Model"
      kindFilter="systemone"
      addedModelValues={routerModel ? [routerModel] : []}
      closeOnSelect={true}
    />
  {/if}

  {#if showPolicyModal}
    <SmartPolicyModal
      isOpen={showPolicyModal}
      onClose={() => (showPolicyModal = false)}
      comboName={combo.name}
      currentPolicy={strategy.smartPolicy || (strategy.sessionSticky === false ? "per-turn" : "smart")}
      currentThreshold={strategy.confidenceThreshold ?? 80}
      onSave={onSetStrategy}
    />
  {/if}
</Card>
