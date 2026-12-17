<script>
  import { untrack } from "svelte";
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { Card, Badge, Button, AddCustomEmbeddingModal, NoAuthProxyCard, ProviderInfoCard } from "$lib/shared/components";
  import ProviderIcon from "$lib/shared/components/ProviderIcon.svelte";
  import {
    MEDIA_PROVIDER_KINDS,
    AI_PROVIDERS,
    OAUTH_PROVIDERS,
    isCustomEmbeddingProvider,
  } from "$lib/shared/constants/providers";
  import ConnectionsCard from "../../../providers/components/ConnectionsCard.svelte";
  import { WEB_LOGIN_PROVIDERS } from "../../../providers/components/WebLoginButton.svelte";
  import ModelsCard from "../../../providers/components/ModelsCard.svelte";
  import { KIND_EXAMPLE_CONFIG } from "./components/exampleShared";
  import EmbeddingExampleCard from "./components/EmbeddingExampleCard.svelte";
  import TtsExampleCard from "./components/TtsExampleCard.svelte";
  import GenericExampleCard from "./components/GenericExampleCard.svelte";
  import SttExampleCard from "./components/SttExampleCard.svelte";

  let kind = $derived(page.params.kind);
  let id = $derived(page.params.id);
  let kindConfig = $derived(MEDIA_PROVIDER_KINDS.find((k) => k.id === kind));
  let isCustom = $derived(isCustomEmbeddingProvider(id) && kind === "embedding");

  let customNode = $state(null);
  let customLoading = $state(false);
  let showEditModal = $state(false);

  $effect(() => {
    const curId = id;
    const custom = isCustom;
    if (!custom) {
      customLoading = false;
      customNode = null;
      return;
    }
    let cancelled = false;
    untrack(() => {
      customLoading = true;
    });
    fetch("/api/provider-nodes", { cache: "no-store" })
      .then((r) => r.json())
      .then((d) => {
        if (cancelled) return;
        customNode = (d.nodes || []).find((n) => n.id === curId) || null;
        customLoading = false;
      })
      .catch(() => {
        if (!cancelled) customLoading = false;
      });
    return () => {
      cancelled = true;
    };
  });

  async function handleDeleteCustom() {
    if (!confirm("Delete this Custom Embedding node?")) return;
    try {
      const res = await fetch(`/api/provider-nodes/${id}`, { method: "DELETE" });
      if (res.ok) goto(`/dashboard/media-providers/${kind}`);
    } catch (error) {
      console.log("Error deleting custom embedding node:", error);
    }
  }

  let builtInProvider = $derived(AI_PROVIDERS[id]);
  let provider = $derived(
    isCustom
      ? customNode
        ? { id, name: customNode.name || "Custom Embedding", color: "#6366F1", textIcon: "CE" }
        : null
      : builtInProvider
  );
  let kinds = $derived(isCustom ? ["embedding"] : provider?.serviceKinds ?? ["llm"]);
  let isValid = $derived(
    Boolean(kindConfig) &&
      (isCustom ? customLoading || Boolean(customNode) : Boolean(builtInProvider) && kinds.includes(kind))
  );
</script>

{#if !isValid}
  <div class="text-text-muted text-sm py-12 text-center">Not found</div>
{:else if isCustom && customLoading}
  <div class="text-text-muted text-sm py-12 text-center">Loading...</div>
{:else if provider}
  <div class="flex flex-col gap-8">
    <div>
      <a
        href={`/dashboard/media-providers/${kind}`}
        class="inline-flex items-center gap-1 text-sm text-text-muted hover:text-primary transition-colors mb-4"
      >
        <span class="material-symbols-outlined text-lg">arrow_back</span>
        {kindConfig.label}
      </a>

      <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:gap-4">
        <div class="size-12 rounded-lg flex items-center justify-center shrink-0" style={`background-color: ${provider.color}15;`}>
          <ProviderIcon
            src={`/providers/${provider.id}.png`}
            alt={provider.name}
            size={48}
            className="object-contain rounded-lg max-w-[48px] max-h-[48px]"
            fallbackText={provider.textIcon || provider.id.slice(0, 2).toUpperCase()}
            fallbackColor={provider.color}
          />
        </div>
        <div class="flex-1">
          <div class="flex flex-wrap items-center gap-2 sm:gap-3">
            <h1 class="text-3xl font-semibold tracking-tight">{provider.name}</h1>
            {#if !isCustom && provider.notice?.apiKeyUrl}
              <a
                href={provider.notice.apiKeyUrl}
                target="_blank"
                rel="noopener noreferrer"
                class="text-xs text-primary hover:underline inline-flex items-center gap-1"
              >
                <span class="material-symbols-outlined text-sm">open_in_new</span>
                Get API Key
              </a>
            {/if}
          </div>
          <div class="flex items-center gap-1.5 mt-1 flex-wrap">
            {#if isCustom}
              <Badge variant="default" size="sm">Custom · {customNode?.prefix}</Badge>
            {/if}
            {#each kinds as k (k)}
              <Badge variant={k === kind ? "primary" : "default"} size="sm">
                {k.toUpperCase()}
              </Badge>
            {/each}
          </div>
        </div>
        {#if isCustom}
          <div class="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:items-center">
            <Button size="sm" variant="secondary" icon="edit" onClick={() => (showEditModal = true)}>Edit</Button>
            <Button size="sm" variant="secondary" icon="delete" onClick={handleDeleteCustom}>Delete</Button>
          </div>
        {/if}
      </div>
    </div>

    {#if !isCustom && provider.kindNotice?.[kind]}
      <div class="flex items-start gap-3 px-4 py-3 rounded-lg bg-amber-500/10 border border-amber-500/30 text-amber-600 dark:text-amber-400">
        <span class="material-symbols-outlined text-[20px] mt-0.5">warning</span>
        <p class="text-sm">{provider.kindNotice[kind]}</p>
      </div>
    {/if}

    {#if !isCustom && provider.notice?.text && !provider.deprecated}
      <div class="flex flex-col gap-2 rounded-lg border border-blue-500/30 bg-blue-500/10 px-3 py-2 sm:flex-row sm:items-center">
        <span class="material-symbols-outlined text-[16px] text-blue-500 shrink-0">info</span>
        <p class="min-w-0 flex-1 text-xs leading-relaxed text-blue-600 dark:text-blue-400">{provider.notice.text}</p>
        {#if provider.notice.apiKeyUrl}
          <a
            href={provider.notice.apiKeyUrl}
            target="_blank"
            rel="noopener noreferrer"
            class="inline-flex justify-center rounded bg-blue-600 px-2 py-1 text-xs font-medium text-white transition-colors hover:bg-blue-700 sm:py-0.5"
          >
            Get API Key →
          </a>
        {/if}
      </div>
    {/if}

    {#if !isCustom && provider.noAuth}
      <NoAuthProxyCard providerId={id} />
    {:else if kind === "stt" && OAUTH_PROVIDERS[id]}
      <Card>
        <p class="text-sm text-text-muted mb-3">This service shares your existing OAuth connections.</p>
        <a href={`/dashboard/providers/${id}`} class="text-primary hover:underline">Manage OAuth connections →</a>
      </Card>
    {:else}
      <ConnectionsCard
        providerId={id}
        isOAuth={false}
        loginProviderId={!isCustom && WEB_LOGIN_PROVIDERS.has(id) ? id : null}
      />
    {/if}

    {#if kind !== "tts" && kind !== "webSearch" && kind !== "webFetch"}
      <ModelsCard
        providerId={id}
        kindFilter={kind}
        providerAliasOverride={isCustom ? customNode?.prefix : undefined}
      />
    {/if}

    {#if !isCustom && (provider.searchConfig || provider.fetchConfig || provider.ttsConfig || provider.sttConfig || provider.embeddingConfig || provider.systemoneConfig || provider.searchViaChat)}
      <ProviderInfoCard
        config={kind === "webFetch"
          ? provider.fetchConfig
          : kind === "tts"
            ? provider.ttsConfig
            : kind === "stt"
              ? provider.sttConfig
              : kind === "embedding"
                ? provider.embeddingConfig
                : kind === "systemone"
                  ? provider.systemoneConfig
                  : provider.searchConfig || {
                      mode: "chat-completions",
                      defaultModel: provider.searchViaChat?.defaultModel,
                      pricingUrl: provider.searchViaChat?.pricingUrl,
                      freeTier: provider.searchViaChat?.freeTier,
                    }}
        {provider}
        title={`${kindConfig.label} Config`}
      />
    {/if}

    {#if kind === "embedding"}
      <EmbeddingExampleCard providerId={id} customAlias={customNode?.prefix} />
    {/if}
    {#if kind === "tts"}
      <TtsExampleCard providerId={id} />
    {/if}
    {#if kind === "stt" && !isCustom}
      <SttExampleCard providerId={id} />
    {/if}
    {#if !isCustom && KIND_EXAMPLE_CONFIG[kind]}
      <GenericExampleCard providerId={id} {kind} />
    {/if}

    {#if isCustom}
      <AddCustomEmbeddingModal
        isOpen={showEditModal}
        node={customNode}
        onClose={() => (showEditModal = false)}
        onSaved={(updated) => {
          customNode = updated;
          showEditModal = false;
        }}
      />
    {/if}
  </div>
{/if}
