<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import {
    api,
    formatContext,
    formatNumber,
    formatRemaining,
    formatUptime
  } from '$lib/api';
  import BrandMark from '$lib/components/BrandMark.svelte';
  import CodeSnippetPanel from '$lib/components/CodeSnippetPanel.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import LocaleMenu from '$lib/components/LocaleMenu.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import { commandPalette } from '$lib/stores/command.svelte';
  import { i18n } from '$lib/stores/i18n.svelte';
  import { theme } from '$lib/stores/theme.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { AuthStatus, PublicModelItem, PublicStatusResponse } from '$lib/types';

  let status = $state<PublicStatusResponse | null>(null);
  let auth = $state<AuthStatus | null>(null);
  let loading = $state(true);
  let refreshing = $state(false);
  let error = $state('');
  let lastUpdated = $state<Date | null>(null);
  let nowTick = $state(Date.now());
  let origin = $state('http://localhost:20128');

  // Interactive filters
  let search = $state('');
  let selectedProvider = $state<string>('all');
  let statusFilter = $state<'all' | 'operational' | 'cooldown' | 'degraded' | 'combo'>('all');
  let capVision = $state(false);
  let capTools = $state(false);
  let capReasoning = $state(false);
  let capPdf = $state(false);
  let showAllRows = $state(false);

  // Slide-over inspector
  let inspected = $state<PublicModelItem | null>(null);
  let pinging = $state(false);
  let pingResult = $state<{
    ok: boolean;
    latencyMs: number;
    status: number;
    error?: string | null;
  } | null>(null);

  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let tickTimer: ReturnType<typeof setInterval> | null = null;

  let canEnterDashboard = $derived(
    auth ? auth.authenticated || !auth.requireLogin : status ? !status.requireLogin : false
  );

  let liveUptime = $derived.by(() => {
    if (!status) return '—';
    const elapsedSinceFetch = lastUpdated
      ? Math.max(0, Math.floor((nowTick - lastUpdated.getTime()) / 1000))
      : 0;
    return formatUptime(status.uptimeSeconds + elapsedSinceFetch);
  });

  function liveRemainingMs(item: PublicModelItem): number | null {
    if (!item.cooldownUntil) return item.remainingMs;
    const ms = Date.parse(item.cooldownUntil) - nowTick;
    return ms > 0 ? ms : 0;
  }

  let filteredModels = $derived.by(() => {
    if (!status) return [];
    const q = search.trim().toLowerCase();
    return status.models.filter((m) => {
      if (selectedProvider !== 'all') {
        if (selectedProvider === 'combo') {
          if (!m.isCombo) return false;
        } else if (m.provider !== selectedProvider) {
          return false;
        }
      }
      if (statusFilter === 'combo') {
        if (!m.isCombo) return false;
      } else if (statusFilter !== 'all' && m.status !== statusFilter) {
        return false;
      }
      if (capVision && !m.capabilities.vision) return false;
      if (capTools && !m.capabilities.tools) return false;
      if (capReasoning && !m.capabilities.reasoning) return false;
      if (capPdf && !m.capabilities.pdf) return false;
      if (q) {
        const matchId = m.id.toLowerCase().includes(q);
        const matchProv = m.providerName.toLowerCase().includes(q) || m.provider.toLowerCase().includes(q);
        const matchMembers = m.comboMembers.some((cm) => cm.toLowerCase().includes(q));
        if (!matchId && !matchProv && !matchMembers) return false;
      }
      return true;
    });
  });

  let visibleModels = $derived(showAllRows ? filteredModels : filteredModels.slice(0, 40));

  let hasActiveFilters = $derived(
    search.trim() !== '' ||
      selectedProvider !== 'all' ||
      statusFilter !== 'all' ||
      capVision ||
      capTools ||
      capReasoning ||
      capPdf
  );

  async function load(silent = false) {
    if (silent) refreshing = true;
    else loading = true;
    error = '';
    try {
      const [st, authRes] = await Promise.all([
        api.publicStatus(),
        api.authStatus().catch(() => null)
      ]);
      status = st;
      if (authRes) auth = authRes;
      lastUpdated = new Date();
      if (inspected) {
        const refreshed = st.models.find((m) => m.id === inspected?.id);
        if (refreshed) inspected = refreshed;
      }
    } catch (err) {
      error = err instanceof Error ? err.message : 'Unable to reach 9Router gateway';
    } finally {
      loading = false;
      refreshing = false;
    }
  }

  function resetFilters() {
    search = '';
    selectedProvider = 'all';
    statusFilter = 'all';
    capVision = false;
    capTools = false;
    capReasoning = false;
    capPdf = false;
    showAllRows = false;
  }

  function openInspector(model: PublicModelItem) {
    inspected = model;
    pingResult = null;
  }

  function closeInspector() {
    inspected = null;
    pingResult = null;
  }

  async function copyText(text: string, label: string) {
    await navigator.clipboard.writeText(text);
    toasts.success(`Copied ${label}`);
  }

  async function runLivePing() {
    if (!inspected || pinging) return;
    pinging = true;
    pingResult = null;
    try {
      const res = await api.testModel(inspected.id);
      pingResult = res;
      if (res.ok) {
        toasts.success(`${inspected.id} responded in ${res.latencyMs}ms`);
      } else {
        toasts.error(res.error || `Ping failed (${res.status})`);
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : 'Ping failed';
      pingResult = { ok: false, latencyMs: 0, status: 401, error: msg };
      toasts.error(msg);
    } finally {
      pinging = false;
    }
  }

  function handleWindowKeydown(e: KeyboardEvent) {
    if (e.key === 'Escape' && inspected) {
      closeInspector();
    }
  }

  let gatewayBannerLabel = $derived.by(() => {
    if (!status) return i18n.t('status.connecting');
    switch (status.gatewayStatus) {
      case 'operational':
        return i18n.t('status.allOperational');
      case 'partial':
        return i18n.t('status.partial');
      case 'degraded':
        return i18n.t('status.degraded');
      default:
        return i18n.t('status.unconfigured');
    }
  });

  let cliEnvBlock = $derived(
    `export OPENAI_BASE_URL="${origin}/v1"\nexport OPENAI_API_KEY="sk-9router-local"\nexport ANTHROPIC_BASE_URL="${origin}"\nexport ANTHROPIC_API_KEY="sk-9router-local"`
  );

  onMount(() => {
    origin = window.location.origin;
    void load(false);
    pollTimer = setInterval(() => void load(true), 30_000);
    tickTimer = setInterval(() => {
      nowTick = Date.now();
    }, 1000);
  });

  onDestroy(() => {
    if (pollTimer) clearInterval(pollTimer);
    if (tickTimer) clearInterval(tickTimer);
  });
</script>

<svelte:head>
  <title>9Router — {i18n.t('landing.title')}</title>
</svelte:head>

<svelte:window onkeydown={handleWindowKeydown} />

<div class="min-h-screen overflow-x-clip bg-canvas text-ink">
  <!-- Architectural top dispatch bar -->
  <header class="sticky top-0 z-30 border-b border-border bg-rail">
    <div class="mx-auto flex h-14 max-w-7xl items-center justify-between gap-3 px-4 sm:px-6">
      <div class="flex min-w-0 items-center gap-3">
        <a href="/" class="flex items-center gap-2.5">
          <BrandMark size={28} />
          <span class="text-sm font-semibold tracking-tight text-ink">9Router</span>
        </a>
        {#if status}
          <span
            class="hidden rounded-md border border-border bg-panel px-1.5 py-0.5 font-mono text-[11px] text-subtle sm:inline-block"
          >
            v{status.version}
          </span>
        {/if}
        <div class="hidden md:block">
          <StatusPill
            status={status?.gatewayStatus ?? 'catalog'}
            label={gatewayBannerLabel}
            pulse={status?.gatewayStatus === 'operational'}
          />
        </div>
      </div>

      <div class="flex items-center gap-2">
        <button
          type="button"
          class="btn btn-secondary btn-sm hidden h-8 gap-2 px-2.5 text-subtle sm:inline-flex"
          onclick={() => commandPalette.open()}
          aria-label="Open command palette"
        >
          <Icon name="search" size={13} />
          <span class="text-xs font-normal">Search</span>
          <span class="kbd">Ctrl K</span>
        </button>

        <LocaleMenu />

        <button
          type="button"
          class="btn btn-secondary btn-sm h-8 w-8 px-0"
          onclick={() => theme.toggle()}
          aria-label="Toggle color theme"
          title={theme.mode === 'dark' ? 'Switch to Light Mode' : 'Switch to Dark Mode'}
        >
          <Icon name={theme.mode === 'dark' ? 'sun' : 'moon'} size={15} />
        </button>

        {#if canEnterDashboard}
          <a href="/dashboard" class="btn btn-primary btn-sm h-8 px-3">
            <span>{i18n.t('nav.openDashboard')}</span>
            <Icon name="arrow-right" size={14} />
          </a>
        {:else}
          <a href="/login" class="btn btn-primary btn-sm h-8 px-3">
            <Icon name="lock" size={13} />
            <span>{i18n.t('nav.signIn')}</span>
          </a>
        {/if}
      </div>
    </div>
  </header>

  <main class="mx-auto max-w-7xl space-y-5 px-4 py-6 sm:px-6">
    <!-- Hero signal header -->
    <section class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
      <div class="max-w-2xl">
        <div class="mb-2 md:hidden">
          <StatusPill
            status={status?.gatewayStatus ?? 'catalog'}
            label={gatewayBannerLabel}
            pulse={status?.gatewayStatus === 'operational'}
          />
        </div>
        <h1 class="text-2xl font-semibold tracking-tight text-ink sm:text-[1.75rem]">
          {i18n.t('landing.title')}
        </h1>
        <p class="mt-1 text-sm text-ink-secondary">
          {i18n.t('landing.subtitle')}
        </p>
      </div>

      <div class="flex flex-wrap items-center gap-2 text-xs text-subtle">
        <span class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel px-2.5 py-1.5 font-mono tnum">
          <Icon name="clock" size={13} class="text-accent" />
          Uptime {liveUptime}
        </span>
        <button
          type="button"
          class="btn btn-secondary btn-sm h-8"
          disabled={refreshing}
          onclick={() => load(true)}
        >
          <Icon name="refresh" size={13} class={refreshing ? 'animate-spin' : ''} />
          <span>{i18n.t('common.refresh')}</span>
        </button>
      </div>
    </section>

    {#if error}
      <div
        role="alert"
        class="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-danger/35 bg-danger-soft px-4 py-3 text-sm text-danger"
      >
        <div class="flex items-center gap-2.5">
          <Icon name="alert" size={16} />
          <span>{error}</span>
        </div>
        <button type="button" class="btn btn-secondary btn-sm" onclick={() => load(false)}>
          Retry
        </button>
      </div>
    {/if}

    {#if status && !status.configured}
      <div
        class="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-warning/35 bg-warning-soft px-4 py-3 text-sm"
      >
        <div class="flex items-center gap-2.5 text-ink">
          <Icon name="radio" size={16} class="shrink-0 text-warning" />
          <span>{i18n.t('landing.setupNotice')}</span>
        </div>
        <a
          href={canEnterDashboard ? '/dashboard/providers' : '/login'}
          class="btn btn-secondary btn-sm"
        >
          {canEnterDashboard ? 'Connect Provider' : i18n.t('nav.signIn')}
        </a>
      </div>
    {/if}

    <!-- Unified architectural KPI strip -->
    <section
      class="sheet grid grid-cols-2 divide-y divide-border sm:grid-cols-4 sm:divide-x sm:divide-y-0"
      aria-label="Gateway summary metrics"
    >
      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">
          {status?.configured ? 'Operational Models' : 'Catalog Models'}
        </div>
        <div class="mt-1 flex items-baseline gap-2 tnum">
          <span class="text-2xl font-semibold tracking-tight text-ink">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary.operationalModels)}
            {:else}
              {formatNumber(status?.summary.totalModels ?? 0)}
            {/if}
          </span>
          {#if status?.configured}
            <span class="font-mono text-xs text-subtle">
              / {formatNumber(status.summary.totalModels)}
            </span>
          {/if}
        </div>
      </div>

      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">
          {status?.configured ? 'Active Providers' : 'Supported Providers'}
        </div>
        <div class="mt-1 flex items-baseline gap-2 tnum">
          <span class="text-2xl font-semibold tracking-tight text-ink">
            {#if loading}
              —
            {:else if status?.configured}
              {formatNumber(status.summary.activeProviders)}
            {:else}
              {formatNumber(status?.summary.catalogProviders ?? 0)}
            {/if}
          </span>
          <span class="text-xs text-subtle">
            {status?.configured ? 'connected' : 'in catalog'}
          </span>
        </div>
      </div>

      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Model Combos</div>
        <div class="mt-1 flex items-baseline gap-2 tnum">
          <span class="text-2xl font-semibold tracking-tight text-ink">
            {loading ? '—' : formatNumber(status?.summary.totalCombos ?? 0)}
          </span>
          <span class="text-xs text-subtle">pipelines</span>
        </div>
      </div>

      <div class="px-4 py-3.5">
        <div class="text-xs font-medium text-subtle">Cooldown / Degraded</div>
        <div class="mt-1 flex items-baseline gap-2 tnum">
          {#if loading}
            <span class="text-2xl font-semibold text-subtle">—</span>
          {:else}
            {@const issues =
              (status?.summary.cooldownModels ?? 0) + (status?.summary.degradedModels ?? 0)}
            <span
              class="text-2xl font-semibold tracking-tight"
              class:text-success={issues === 0}
              class:text-warning={issues > 0 && (status?.summary.degradedModels ?? 0) === 0}
              class:text-danger={(status?.summary.degradedModels ?? 0) > 0}
            >
              {formatNumber(issues)}
            </span>
            <span class="text-xs text-subtle">
              {issues === 0 ? 'all clear' : 'active locks'}
            </span>
          {/if}
        </div>
      </div>
    </section>

    <!-- Clickable Provider Signal Rail -->
    {#if status && status.providers.length > 0}
      <section aria-label="Filter by provider" class="space-y-2">
        <div class="flex items-center justify-between">
          <h2 class="text-xs font-semibold tracking-wide text-subtle uppercase">
            Provider Signal Rail
          </h2>
          {#if selectedProvider !== 'all'}
            <button
              type="button"
              class="text-xs font-medium text-accent hover:underline"
              onclick={() => (selectedProvider = 'all')}
            >
              Show all providers
            </button>
          {/if}
        </div>

        <div class="flex flex-wrap gap-1.5">
          <button
            type="button"
            class="inline-flex items-center gap-2 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors"
            class:border-accent={selectedProvider === 'all'}
            class:bg-accent-soft={selectedProvider === 'all'}
            class:text-accent={selectedProvider === 'all'}
            class:border-border={selectedProvider !== 'all'}
            class:bg-panel={selectedProvider !== 'all'}
            class:text-ink-secondary={selectedProvider !== 'all'}
            class:hover:border-border-strong={selectedProvider !== 'all'}
            onclick={() => (selectedProvider = 'all')}
          >
            <span>All Providers</span>
            <span class="font-mono text-[11px] opacity-75 tnum">{status.summary.totalModels}</span>
          </button>

          {#if status.summary.totalCombos > 0}
            <button
              type="button"
              class="inline-flex items-center gap-2 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors"
              class:border-combo={selectedProvider === 'combo'}
              class:bg-combo-soft={selectedProvider === 'combo'}
              class:text-combo={selectedProvider === 'combo'}
              class:border-border={selectedProvider !== 'combo'}
              class:bg-panel={selectedProvider !== 'combo'}
              class:text-ink-secondary={selectedProvider !== 'combo'}
              onclick={() =>
                (selectedProvider = selectedProvider === 'combo' ? 'all' : 'combo')}
            >
              <span class="h-1.5 w-1.5 rounded-full bg-combo"></span>
              <span>Combos</span>
              <span class="font-mono text-[11px] opacity-75 tnum">
                {status.summary.totalCombos}
              </span>
            </button>
          {/if}

          {#each status.providers.slice(0, 18) as prov (prov.id)}
            {@const active = selectedProvider === prov.id}
            <button
              type="button"
              class="inline-flex items-center gap-2 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-colors"
              class:border-accent={active}
              class:bg-accent-soft={active}
              class:text-accent={active}
              class:border-border={!active}
              class:bg-panel={!active}
              class:text-ink={!active}
              class:hover:border-border-strong={!active}
              onclick={() => (selectedProvider = active ? 'all' : prov.id)}
            >
              <span
                class="h-1.5 w-1.5 rounded-full"
                class:bg-success={prov.status === 'operational'}
                class:bg-warning={prov.status === 'cooldown'}
                class:bg-danger={prov.status === 'degraded'}
                class:bg-subtle={prov.status === 'catalog'}
              ></span>
              <ProviderIcon providerId={prov.id} src={prov.icon} label={prov.name} size={16} />
              <span>{prov.name}</span>
              <span class="font-mono text-[11px] text-subtle tnum">{prov.modelCount}</span>
            </button>
          {/each}
        </div>
      </section>
    {/if}

    <!-- Main Interactive Model Status Board -->
    <section class="sheet overflow-hidden" aria-label="Model Status Table">
      <!-- Filter bar -->
      <div class="flex flex-col gap-3 border-b border-border bg-rail/60 p-3.5 lg:flex-row lg:items-center lg:justify-between">
        <div class="relative flex-1 lg:max-w-sm">
          <Icon
            name="search"
            size={15}
            class="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-subtle"
          />
          <input
            bind:value={search}
            type="search"
            class="field pl-9"
            placeholder="Filter by model ID, provider, or combo…"
            aria-label="Filter models"
          />
        </div>

        <div class="flex flex-wrap items-center gap-1.5">
          <!-- Status filter group -->
          <div class="inline-flex rounded-lg border border-border bg-panel p-0.5">
            {#each [
              { id: 'all', label: 'All' },
              { id: 'operational', label: 'Operational' },
              { id: 'cooldown', label: 'Cooldown' },
              { id: 'combo', label: 'Combos' }
            ] as st}
              <button
                type="button"
                class="rounded-md px-2.5 py-1 text-xs font-medium transition-colors"
                class:bg-accent={statusFilter === st.id}
                class:text-accent-ink={statusFilter === st.id}
                class:text-subtle={statusFilter !== st.id}
                class:hover:text-ink={statusFilter !== st.id}
                onclick={() =>
                  (statusFilter = st.id as 'all' | 'operational' | 'cooldown' | 'degraded' | 'combo')}
              >
                {st.label}
              </button>
            {/each}
          </div>

          <!-- Capability chips -->
          <button
            type="button"
            class="btn btn-sm h-7 border"
            class:border-accent={capVision}
            class:bg-accent-soft={capVision}
            class:text-accent={capVision}
            class:border-border={!capVision}
            class:bg-panel={!capVision}
            class:text-subtle={!capVision}
            onclick={() => (capVision = !capVision)}
          >
            Vision
          </button>
          <button
            type="button"
            class="btn btn-sm h-7 border"
            class:border-accent={capTools}
            class:bg-accent-soft={capTools}
            class:text-accent={capTools}
            class:border-border={!capTools}
            class:bg-panel={!capTools}
            class:text-subtle={!capTools}
            onclick={() => (capTools = !capTools)}
          >
            Tools
          </button>
          <button
            type="button"
            class="btn btn-sm h-7 border"
            class:border-accent={capReasoning}
            class:bg-accent-soft={capReasoning}
            class:text-accent={capReasoning}
            class:border-border={!capReasoning}
            class:bg-panel={!capReasoning}
            class:text-subtle={!capReasoning}
            onclick={() => (capReasoning = !capReasoning)}
          >
            Reasoning
          </button>
          <button
            type="button"
            class="btn btn-sm h-7 border"
            class:border-accent={capPdf}
            class:bg-accent-soft={capPdf}
            class:text-accent={capPdf}
            class:border-border={!capPdf}
            class:bg-panel={!capPdf}
            class:text-subtle={!capPdf}
            onclick={() => (capPdf = !capPdf)}
          >
            PDF
          </button>

          {#if hasActiveFilters}
            <button
              type="button"
              class="btn btn-ghost btn-sm h-7 text-xs text-accent"
              onclick={resetFilters}
            >
              Reset
            </button>
          {/if}
        </div>
      </div>

      <!-- Table status header -->
      <div class="flex items-center justify-between border-b border-border px-4 py-2 text-xs text-subtle">
        <span class="tnum">
          Showing <strong class="text-ink">{formatNumber(visibleModels.length)}</strong> of
          <strong class="text-ink">{formatNumber(filteredModels.length)}</strong> matching models
        </span>
        <span class="hidden sm:inline">Click any row to inspect snippets &amp; limits</span>
      </div>

      {#if loading}
        <div class="divide-y divide-border">
          {#each [1, 2, 3, 4, 5, 6] as _}
            <div class="flex items-center justify-between gap-4 px-4 py-3.5">
              <div class="h-4 w-56 animate-pulse rounded bg-panel-subtle"></div>
              <div class="h-4 w-24 animate-pulse rounded bg-panel-subtle"></div>
              <div class="h-5 w-20 animate-pulse rounded-full bg-panel-subtle"></div>
            </div>
          {/each}
        </div>
      {:else if filteredModels.length === 0}
        <div class="px-6 py-12 text-center">
          <p class="text-sm font-medium text-ink">No models match the active filters</p>
          <p class="mt-1 text-xs text-subtle">
            Clear your search query or capability filters to view all gateway models.
          </p>
          {#if hasActiveFilters}
            <button type="button" class="btn btn-secondary btn-sm mt-4" onclick={resetFilters}>
              Clear filters
            </button>
          {/if}
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-sm">
            <thead>
              <tr class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase">
                <th class="px-4 py-2.5">Model ID</th>
                <th class="hidden px-3 py-2.5 sm:table-cell">Provider</th>
                <th class="hidden px-3 py-2.5 md:table-cell">Context / Out</th>
                <th class="hidden px-3 py-2.5 lg:table-cell">Capabilities</th>
                <th class="px-3 py-2.5 text-right">Status</th>
                <th class="w-16 px-3 py-2.5 text-right"><span class="sr-only">Actions</span></th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each visibleModels as model (model.id)}
                {@const rem = model.status === 'cooldown' ? liveRemainingMs(model) : null}
                <tr
                  class="group cursor-pointer transition-colors hover:bg-panel-subtle/70"
                  class:bg-accent-soft={inspected?.id === model.id}
                  onclick={() => openInspector(model)}
                >
                  <td class="px-4 py-2.5">
                    <div class="flex items-start gap-2.5">
                      {#if model.isCombo}
                        <span
                          class="mt-px inline-flex h-5 w-5 shrink-0 items-center justify-center rounded-md bg-combo-soft text-combo"
                          aria-hidden="true"
                        >
                          <Icon name="layers" size={12} />
                        </span>
                      {:else}
                        <ProviderIcon
                          providerId={model.provider}
                          modelId={model.id}
                          src={model.icon}
                          label={model.providerName}
                          size={20}
                          class="mt-px"
                        />
                      {/if}
                      <div class="min-w-0">
                    <div class="flex items-center gap-2">
                      <span class="font-mono text-[13px] font-medium text-ink break-all">
                        {model.id}
                      </span>
                      {#if model.isCombo}
                        <span class="pill pill-combo">Combo</span>
                      {/if}
                    </div>
                    <div class="mt-0.5 text-xs text-subtle sm:hidden">
                      {model.providerName}
                      {#if model.contextLength}
                        · {formatContext(model.contextLength)} ctx
                      {/if}
                    </div>
                    {#if model.isCombo && model.comboMembers.length > 0}
                      <div class="mt-0.5 max-w-[210px] truncate font-mono text-[11px] text-subtle sm:max-w-md">
                        {model.comboMembers.join(' → ')}
                      </div>
                    {/if}
                      </div>
                    </div>
                  </td>

                  <td class="hidden px-3 py-2.5 text-xs text-ink-secondary sm:table-cell">
                    <span class="inline-flex items-center gap-1.5">
                      {#if !model.isCombo}
                        <ProviderIcon
                          providerId={model.provider}
                          src={model.providerIcon}
                          label={model.providerName}
                          size={14}
                        />
                      {/if}
                      <span>{model.providerName}</span>
                    </span>
                  </td>

                  <td class="hidden px-3 py-2.5 font-mono text-xs text-subtle tnum md:table-cell">
                    {#if model.contextLength || model.maxOutput}
                      <span class="text-ink-secondary">{formatContext(model.contextLength)}</span>
                      <span class="opacity-50"> / </span>
                      <span>{formatContext(model.maxOutput)}</span>
                    {:else}
                      —
                    {/if}
                  </td>

                  <td class="hidden px-3 py-2.5 lg:table-cell">
                    <div class="flex flex-wrap gap-1">
                      {#if model.capabilities.vision}
                        <span class="pill pill-neutral text-[10px]">Vision</span>
                      {/if}
                      {#if model.capabilities.reasoning}
                        <span class="pill pill-accent text-[10px]">Reasoning</span>
                      {/if}
                      {#if model.capabilities.tools}
                        <span class="pill pill-neutral text-[10px]">Tools</span>
                      {/if}
                      {#if model.capabilities.pdf}
                        <span class="pill pill-neutral text-[10px]">PDF</span>
                      {/if}
                      {#if model.capabilities.audioInput}
                        <span class="pill pill-neutral text-[10px]">Audio</span>
                      {/if}
                      {#if model.capabilities.videoInput}
                        <span class="pill pill-neutral text-[10px]">Video</span>
                      {/if}
                    </div>
                  </td>

                  <td class="px-3 py-2.5 text-right">
                    <div class="inline-flex flex-col items-end gap-0.5">
                      <StatusPill status={model.status} />
                      {#if rem !== null && rem > 0}
                        <span class="font-mono text-[10px] text-warning tnum">
                          {formatRemaining(rem)} left
                        </span>
                      {/if}
                    </div>
                  </td>

                  <td class="px-3 py-2.5 text-right">
                    <div class="inline-flex items-center gap-1">
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm hidden h-7 w-7 px-0 text-subtle hover:text-ink sm:inline-flex"
                        title="Copy model ID"
                        aria-label="Copy {model.id}"
                        onclick={(e) => {
                          e.stopPropagation();
                          void copyText(model.id, model.id);
                        }}
                      >
                        <Icon name="copy" size={13} />
                      </button>
                      <Icon
                        name="chevron-right"
                        size={14}
                        class="text-subtle transition-transform group-hover:translate-x-0.5 group-hover:text-ink"
                      />
                    </div>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>

        {#if filteredModels.length > 40 && !showAllRows}
          <div class="border-t border-border bg-panel-subtle/50 px-4 py-2.5 text-center">
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              onclick={() => (showAllRows = true)}
            >
              Show all {formatNumber(filteredModels.length)} matching models
            </button>
          </div>
        {/if}
      {/if}
    </section>

    <!-- Drop-in Endpoints & Quick Connect Strip -->
    <section class="grid gap-5 lg:grid-cols-5" aria-label="Gateway endpoints">
      <div class="sheet min-w-0 overflow-hidden lg:col-span-3">
        <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">{i18n.t('landing.endpointsTitle')}</h2>
          <span class="font-mono text-xs text-subtle">{origin}</span>
        </div>
        <div class="divide-y divide-border">
          {#each status?.endpoints ?? [] as ep (ep.path)}
            <div class="flex items-center justify-between gap-3 px-4 py-2.5 text-xs">
              <div class="min-w-0">
                <div class="flex items-center gap-2">
                  <span
                    class="rounded border border-border bg-panel-subtle px-1.5 py-0.5 font-mono text-[10px] font-semibold text-accent"
                  >
                    {ep.method}
                  </span>
                  <span class="font-medium text-ink">{ep.protocol}</span>
                </div>
                <code class="mt-0.5 block truncate font-mono text-[12px] text-subtle">
                  {ep.path}
                </code>
              </div>
              <button
                type="button"
                class="btn btn-secondary btn-sm shrink-0"
                onclick={() => copyText(`${origin}${ep.path}`, ep.protocol)}
              >
                <Icon name="copy" size={12} />
                <span>Copy</span>
              </button>
            </div>
          {/each}
        </div>
      </div>

      <div class="sheet flex min-w-0 flex-col overflow-hidden lg:col-span-2">
        <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-3">
          <h2 class="text-sm font-semibold text-ink">CLI &amp; SDK Environment</h2>
          <button
            type="button"
            class="btn btn-ghost btn-sm h-7 px-2 text-xs"
            onclick={() => copyText(cliEnvBlock, 'environment variables')}
          >
            <Icon name="copy" size={12} />
            <span>Copy</span>
          </button>
        </div>
        <div class="flex flex-1 flex-col justify-between p-4">
          <p class="text-xs leading-relaxed text-ink-secondary">
            Point OpenAI SDKs, Anthropic SDKs, Claude Code, or Codex CLI directly at this local
            9Router endpoint. Credentials stay encrypted on the gateway host.
          </p>
          <pre
            class="mt-3 overflow-x-auto rounded-lg border border-border bg-panel-subtle p-3 font-mono text-[11.5px] leading-relaxed text-ink"
          ><code>{cliEnvBlock}</code></pre>
          <div class="mt-3 flex items-center justify-between text-xs text-subtle">
            <span>Local loopback requests work without an API key by default.</span>
            <a
              href={canEnterDashboard ? '/dashboard/keys' : '/login'}
              class="font-medium text-accent hover:underline"
            >
              Manage keys
            </a>
          </div>
        </div>
      </div>
    </section>
  </main>

  <footer class="mt-8 border-t border-border bg-rail/60">
    <div
      class="mx-auto flex max-w-7xl flex-wrap items-center justify-between gap-2 px-4 py-4 text-xs text-subtle sm:px-6"
    >
      <div class="flex items-center gap-2">
        <span class="font-semibold text-ink">9Router</span>
        <span>·</span>
        <span>Rust Native AI Gateway</span>
      </div>
      <div class="flex items-center gap-4">
        <span class="font-mono">Zero credentials exposed on public status</span>
        <a href={canEnterDashboard ? '/dashboard' : '/login'} class="font-medium text-accent hover:underline">
          {canEnterDashboard ? i18n.t('nav.openDashboard') : i18n.t('nav.signIn')}
        </a>
      </div>
    </div>
  </footer>
</div>

<!-- Slide-over Model Inspector Drawer -->
{#if inspected}
  <div
    class="fixed inset-0 z-40 flex justify-end bg-black/45"
    role="dialog"
    aria-modal="true"
    aria-label="Inspect model {inspected.id}"
  >
    <button
      type="button"
      class="flex-1 cursor-default"
      aria-label="Close inspector"
      onclick={closeInspector}
    ></button>

    <aside
      class="flex h-full w-full max-w-lg flex-col border-l border-border-strong bg-panel shadow-xl"
    >
      <div class="flex items-start justify-between gap-3 border-b border-border bg-rail px-5 py-4">
        <div class="flex min-w-0 items-start gap-3">
          {#if inspected.isCombo}
            <span
              class="mt-0.5 inline-flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-combo-soft text-combo"
              aria-hidden="true"
            >
              <Icon name="layers" size={18} />
            </span>
          {:else}
            <ProviderIcon
              providerId={inspected.provider}
              modelId={inspected.id}
              src={inspected.icon}
              label={inspected.providerName}
              size={36}
              class="mt-0.5"
            />
          {/if}
        <div class="min-w-0">
          <div class="flex items-center gap-2">
            <StatusPill status={inspected.status} />
            {#if inspected.isCombo}
              <span class="pill pill-combo">Combo</span>
            {/if}
          </div>
          <h2 class="mt-2 break-all font-mono text-base font-semibold text-ink">
            {inspected.id}
          </h2>
          <p class="mt-0.5 text-xs text-subtle">
            {inspected.providerName}
            {#if inspected.cooldownUntil}
              {@const rem = liveRemainingMs(inspected)}
              {#if rem !== null && rem > 0}
                · Cooldown resets in <strong class="text-warning tnum">{formatRemaining(rem)}</strong>
              {/if}
            {/if}
          </p>
        </div>
        </div>
        <button
          type="button"
          class="btn btn-secondary btn-sm h-8 w-8 shrink-0 px-0"
          onclick={closeInspector}
          aria-label="Close inspector"
        >
          <Icon name="x" size={15} />
        </button>
      </div>

      <div class="flex-1 space-y-5 overflow-y-auto p-5">
        <!-- Quick Actions -->
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            class="btn btn-primary btn-sm"
            onclick={() => inspected && copyText(inspected.id, inspected.id)}
          >
            <Icon name="copy" size={13} />
            <span>Copy Model ID</span>
          </button>

          {#if canEnterDashboard}
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              disabled={pinging}
              onclick={runLivePing}
            >
              <Icon name="zap" size={13} />
              <span>{pinging ? 'Pinging…' : 'Live Ping'}</span>
            </button>
            <a href="/dashboard/translator" class="btn btn-secondary btn-sm">
              <Icon name="code" size={13} />
              <span>Translator</span>
            </a>
          {:else}
            <a href="/login" class="btn btn-secondary btn-sm">
              <Icon name="lock" size={13} />
              <span>Sign in to Live Ping</span>
            </a>
          {/if}
        </div>

        {#if pingResult}
          <div
            class="rounded-lg border px-3.5 py-2.5 text-xs"
            class:border-success={pingResult.ok}
            class:bg-success-soft={pingResult.ok}
            class:text-success={pingResult.ok}
            class:border-danger={!pingResult.ok}
            class:bg-danger-soft={!pingResult.ok}
            class:text-danger={!pingResult.ok}
          >
            {#if pingResult.ok}
              <strong class="font-semibold">Live Ping OK</strong> — HTTP {pingResult.status} in
              <span class="font-mono tnum">{pingResult.latencyMs}ms</span>
            {:else}
              <strong class="font-semibold">Ping failed</strong> (HTTP {pingResult.status}):
              {pingResult.error}
            {/if}
          </div>
        {/if}

        <!-- Limits & Specs -->
        <div class="grid grid-cols-2 gap-3">
          <div class="sheet-subtle px-3.5 py-2.5">
            <div class="text-[11px] font-medium text-subtle">Context Window</div>
            <div class="mt-0.5 font-mono text-base font-semibold text-ink tnum">
              {formatContext(inspected.contextLength)}
            </div>
          </div>
          <div class="sheet-subtle px-3.5 py-2.5">
            <div class="text-[11px] font-medium text-subtle">Max Output</div>
            <div class="mt-0.5 font-mono text-base font-semibold text-ink tnum">
              {formatContext(inspected.maxOutput)}
            </div>
          </div>
        </div>

        {#if inspected.isCombo && inspected.comboMembers.length > 0}
          <div>
            <h3 class="text-xs font-semibold tracking-wide text-subtle uppercase">
              Routing Pipeline Order
            </h3>
            <ol class="mt-2 space-y-1.5">
              {#each inspected.comboMembers as member, idx}
                <li
                  class="flex items-center gap-2.5 rounded-lg border border-border bg-panel-subtle px-3 py-2 font-mono text-xs text-ink"
                >
                  <span
                    class="flex h-5 w-5 shrink-0 items-center justify-center rounded bg-accent-soft text-[11px] font-semibold text-accent tnum"
                  >
                    {idx + 1}
                  </span>
                  <ProviderIcon modelId={member} label={member} size={16} />
                  <span class="truncate">{member}</span>
                </li>
              {/each}
            </ol>
          </div>
        {:else}
          <div>
            <h3 class="text-xs font-semibold tracking-wide text-subtle uppercase">
              Declared Capabilities
            </h3>
            <div class="mt-2 grid grid-cols-3 gap-2 text-xs">
              {#each [
                { label: 'Tools', on: inspected.capabilities.tools },
                { label: 'Vision', on: inspected.capabilities.vision },
                { label: 'Reasoning', on: inspected.capabilities.reasoning },
                { label: 'PDF Input', on: inspected.capabilities.pdf },
                { label: 'Audio In', on: inspected.capabilities.audioInput },
                { label: 'Video In', on: inspected.capabilities.videoInput }
              ] as cap}
                <div
                  class="flex items-center justify-between rounded-lg border px-2.5 py-1.5"
                  class:border-border={cap.on}
                  class:bg-panel={cap.on}
                  class:text-ink={cap.on}
                  class:border-border-strong={!cap.on}
                  class:bg-panel-subtle={!cap.on}
                  class:text-subtle={!cap.on}
                  class:opacity-60={!cap.on}
                >
                  <span>{cap.label}</span>
                  <Icon name={cap.on ? 'check' : 'x'} size={12} class={cap.on ? 'text-success' : ''} />
                </div>
              {/each}
            </div>
          </div>
        {/if}

        <div>
          <h3 class="mb-2 text-xs font-semibold tracking-wide text-subtle uppercase">
            Quick Request Snippets
          </h3>
          <CodeSnippetPanel modelId={inspected.id} {origin} />
        </div>
      </div>
    </aside>
  </div>
{/if}
