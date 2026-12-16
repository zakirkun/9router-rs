<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError, formatTimestamp } from '$lib/api';
  import { BUILTIN_PROVIDERS } from '$lib/providers';
  import type { ProviderConnection, ProviderNode } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let tab = $state<'connections' | 'nodes'>('connections');
  let loading = $state(true);
  let connections = $state<ProviderConnection[]>([]);
  let nodes = $state<ProviderNode[]>([]);

  // Connection form state
  let showConnForm = $state(false);
  let editingConnId = $state<string | null>(null);
  let connProvider = $state('openai');
  let connCustomProvider = $state('');
  let connName = $state('');
  let connApiKey = $state('');
  let connPriority = $state('1');
  let connDefaultModel = $state('');
  let connProxyEnabled = $state(false);
  let connProxyUrl = $state('');
  let connNoProxy = $state('');
  let connSaving = $state(false);
  let confirmDeleteConnId = $state<string | null>(null);

  // Custom node form state
  let showNodeForm = $state(false);
  let editingNodeId = $state<string | null>(null);
  let nodeType = $state<'openai-compatible' | 'anthropic-compatible' | 'custom-embedding'>(
    'openai-compatible'
  );
  let nodeApiType = $state<'chat' | 'responses'>('chat');
  let nodeName = $state('');
  let nodePrefix = $state('');
  let nodeBaseUrl = $state('https://api.openai.com/v1');
  let nodeSaving = $state(false);
  let confirmDeleteNodeId = $state<string | null>(null);

  async function load() {
    loading = true;
    try {
      const [pRes, nRes] = await Promise.all([api.listProviders(), api.listNodes()]);
      connections = pRes.connections;
      nodes = nRes.nodes;
    } catch (e) {
      toasts.error(e instanceof Error ? e.message : 'Failed to load providers');
    } finally {
      loading = false;
    }
  }

  onMount(load);

  function openNewConn() {
    editingConnId = null;
    connProvider = 'openai';
    connCustomProvider = '';
    connName = '';
    connApiKey = '';
    connPriority = '1';
    connDefaultModel = '';
    connProxyEnabled = false;
    connProxyUrl = '';
    connNoProxy = '';
    showConnForm = true;
  }

  function openEditConn(c: ProviderConnection) {
    editingConnId = c.id;
    connProvider = c.provider;
    connCustomProvider = '';
    connName = c.name || '';
    connApiKey = '';
    connPriority = String(c.priority ?? 1);
    connDefaultModel = c.defaultModel || '';
    const psd = c.providerSpecificData || {};
    connProxyEnabled = Boolean(psd.connectionProxyEnabled);
    connProxyUrl = String(psd.connectionProxyUrl || '');
    connNoProxy = String(psd.connectionNoProxy || '');
    showConnForm = true;
  }

  async function saveConnection(e: SubmitEvent) {
    e.preventDefault();
    if (connSaving) return;
    connSaving = true;
    try {
      const providerId =
        connProvider === '__custom__' ? connCustomProvider.trim() : connProvider;
      const priorityNum = Number.parseInt(connPriority, 10);

      if (editingConnId) {
        const patch: Record<string, unknown> = {
          name: connName.trim() || undefined,
          priority: Number.isFinite(priorityNum) ? priorityNum : 1,
          defaultModel: connDefaultModel.trim() || null,
          connectionProxyEnabled: connProxyEnabled,
          connectionProxyUrl: connProxyUrl.trim(),
          connectionNoProxy: connNoProxy.trim()
        };
        if (connApiKey.trim()) {
          patch.apiKey = connApiKey.trim();
        }
        await api.updateProvider(editingConnId, patch);
        toasts.success('Connection updated');
      } else {
        const payload: Record<string, unknown> = {
          provider: providerId,
          name: connName.trim() || undefined,
          apiKey: connApiKey.trim() || undefined,
          priority: Number.isFinite(priorityNum) ? priorityNum : 1,
          defaultModel: connDefaultModel.trim() || undefined,
          connectionProxyEnabled: connProxyEnabled,
          connectionProxyUrl: connProxyUrl.trim(),
          connectionNoProxy: connNoProxy.trim()
        };
        await api.createProvider(payload);
        toasts.success('Connection added');
      }
      showConnForm = false;
      editingConnId = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof ApiError ? err.message : 'Failed to save connection');
    } finally {
      connSaving = false;
    }
  }

  async function toggleConnActive(c: ProviderConnection) {
    try {
      await api.updateProvider(c.id, { isActive: !c.isActive });
      connections = connections.map((item) =>
        item.id === c.id ? { ...item, isActive: !c.isActive } : item
      );
      toasts.success(c.isActive ? 'Connection disabled' : 'Connection enabled');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update status');
    }
  }

  async function removeConnection(id: string) {
    try {
      await api.deleteProvider(id);
      confirmDeleteConnId = null;
      toasts.success('Connection deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete connection');
    }
  }

  function openNewNode() {
    editingNodeId = null;
    nodeType = 'openai-compatible';
    nodeApiType = 'chat';
    nodeName = '';
    nodePrefix = '';
    nodeBaseUrl = 'https://api.openai.com/v1';
    showNodeForm = true;
  }

  function openEditNode(n: ProviderNode) {
    editingNodeId = n.id;
    nodeType = (n.type as typeof nodeType) || 'openai-compatible';
    nodeApiType = (n.apiType as 'chat' | 'responses') || 'chat';
    nodeName = n.name;
    nodePrefix = n.prefix;
    nodeBaseUrl = n.baseUrl;
    showNodeForm = true;
  }

  function handleNodeTypeChange(nextType: typeof nodeType) {
    nodeType = nextType;
    if (!editingNodeId) {
      nodeBaseUrl =
        nextType === 'anthropic-compatible'
          ? 'https://api.anthropic.com/v1'
          : 'https://api.openai.com/v1';
    }
  }

  async function saveNode(e: SubmitEvent) {
    e.preventDefault();
    if (nodeSaving) return;
    nodeSaving = true;
    try {
      const payload: Record<string, unknown> = {
        type: nodeType,
        name: nodeName.trim(),
        prefix: nodePrefix.trim(),
        baseUrl: nodeBaseUrl.trim()
      };
      if (nodeType === 'openai-compatible') {
        payload.apiType = nodeApiType;
      }
      if (editingNodeId) {
        await api.updateNode(editingNodeId, payload);
        toasts.success('Provider node updated');
      } else {
        await api.createNode(payload);
        toasts.success('Provider node created');
      }
      showNodeForm = false;
      editingNodeId = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save provider node');
    } finally {
      nodeSaving = false;
    }
  }

  async function removeNode(id: string) {
    try {
      await api.deleteNode(id);
      confirmDeleteNodeId = null;
      toasts.success('Provider node deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete provider node');
    }
  }

  function isCoolingDown(c: ProviderConnection): boolean {
    if (!c.rateLimitedUntil) return false;
    const until = Date.parse(c.rateLimitedUntil);
    return Number.isFinite(until) && until > Date.now();
  }
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Providers</h1>
      <p class="mt-0.5 text-sm text-muted">
        Upstream accounts, API keys, priority ordering, and custom compatible provider nodes.
      </p>
    </div>

    <div class="flex items-center gap-2">
      {#if tab === 'connections'}
        <button
          type="button"
          onclick={openNewConn}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Add Connection</span>
        </button>
      {:else}
        <button
          type="button"
          onclick={openNewNode}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Add Custom Node</span>
        </button>
      {/if}
    </div>
  </div>

  <!-- Tabs -->
  <div class="flex items-center gap-1 border-b border-border">
    <button
      type="button"
      onclick={() => (tab = 'connections')}
      class="border-b-2 px-3 py-2 text-sm font-medium transition-colors"
      class:border-accent={tab === 'connections'}
      class:text-ink={tab === 'connections'}
      class:border-transparent={tab !== 'connections'}
      class:text-muted={tab !== 'connections'}
    >
      Connections
      <span class="ml-1.5 font-mono text-xs text-subtle tabular-nums">{connections.length}</span>
    </button>
    <button
      type="button"
      onclick={() => (tab = 'nodes')}
      class="border-b-2 px-3 py-2 text-sm font-medium transition-colors"
      class:border-accent={tab === 'nodes'}
      class:text-ink={tab === 'nodes'}
      class:border-transparent={tab !== 'nodes'}
      class:text-muted={tab !== 'nodes'}
    >
      Custom Nodes
      <span class="ml-1.5 font-mono text-xs text-subtle tabular-nums">{nodes.length}</span>
    </button>
  </div>

  {#if tab === 'connections'}
    <!-- Inline Add / Edit Connection Panel -->
    {#if showConnForm}
      <form
        onsubmit={saveConnection}
        class="space-y-4 rounded-lg border border-border-strong bg-panel p-4"
      >
        <div class="flex items-center justify-between">
          <h2 class="text-sm font-semibold text-ink">
            {editingConnId ? 'Edit Connection' : 'Add Provider Connection'}
          </h2>
          <button
            type="button"
            onclick={() => (showConnForm = false)}
            class="text-subtle hover:text-ink"
            aria-label="Close form"
          >
            <Icon name="x" size={16} />
          </button>
        </div>

        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {#if !editingConnId}
            <div>
              <label for="conn-provider" class="mb-1 block text-xs font-medium text-muted">
                Provider
              </label>
              <select
                id="conn-provider"
                bind:value={connProvider}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <optgroup label="Built-in Providers">
                  {#each BUILTIN_PROVIDERS as p (p.id)}
                    <option value={p.id}>{p.label} ({p.id})</option>
                  {/each}
                </optgroup>
                {#if nodes.length > 0}
                  <optgroup label="Custom Provider Nodes">
                    {#each nodes as n (n.id)}
                      <option value={n.id}>{n.name} ({n.prefix})</option>
                    {/each}
                  </optgroup>
                {/if}
                <option value="__custom__">Other registered provider ID…</option>
              </select>
            </div>
          {/if}

          {#if !editingConnId && connProvider === '__custom__'}
            <div>
              <label for="conn-custom-provider" class="mb-1 block text-xs font-medium text-muted">
                Provider ID
              </label>
              <input
                id="conn-custom-provider"
                type="text"
                required
                bind:value={connCustomProvider}
                placeholder="e.g. azure, bedrock, vertex"
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
              />
            </div>
          {/if}

          <div>
            <label for="conn-name" class="mb-1 block text-xs font-medium text-muted">
              Display Name
            </label>
            <input
              id="conn-name"
              type="text"
              bind:value={connName}
              placeholder="e.g. Primary OpenAI"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            />
          </div>

          <div>
            <label for="conn-apikey" class="mb-1 block text-xs font-medium text-muted">
              {editingConnId ? 'API Key (leave blank to keep current)' : 'API Key'}
            </label>
            <input
              id="conn-apikey"
              type="password"
              bind:value={connApiKey}
              required={!editingConnId && connProvider !== 'ollama-local'}
              placeholder={editingConnId ? '••••••••' : 'sk-...'}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>

          <div>
            <label for="conn-priority" class="mb-1 block text-xs font-medium text-muted">
              Priority (lower runs first)
            </label>
            <input
              id="conn-priority"
              type="number"
              min="1"
              max="999"
              bind:value={connPriority}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink tabular-nums"
            />
          </div>

          <div>
            <label for="conn-default-model" class="mb-1 block text-xs font-medium text-muted">
              Default Model (optional)
            </label>
            <input
              id="conn-default-model"
              type="text"
              bind:value={connDefaultModel}
              placeholder="e.g. gpt-4o"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>
        </div>

        <div class="border-t border-border pt-3">
          <label class="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-muted">
            <input type="checkbox" bind:checked={connProxyEnabled} class="rounded border-border" />
            <span>Use per-connection outbound proxy</span>
          </label>

          {#if connProxyEnabled}
            <div class="mt-3 grid gap-3 sm:grid-cols-2">
              <div>
                <label for="conn-proxy-url" class="mb-1 block text-xs font-medium text-muted">
                  Proxy URL
                </label>
                <input
                  id="conn-proxy-url"
                  type="url"
                  required
                  bind:value={connProxyUrl}
                  placeholder="http://127.0.0.1:7890"
                  class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
                />
              </div>
              <div>
                <label for="conn-no-proxy" class="mb-1 block text-xs font-medium text-muted">
                  No-Proxy Hosts (comma-separated)
                </label>
                <input
                  id="conn-no-proxy"
                  type="text"
                  bind:value={connNoProxy}
                  placeholder="localhost,127.0.0.1"
                  class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
                />
              </div>
            </div>
          {/if}
        </div>

        <div class="flex items-center justify-end gap-2">
          <button
            type="button"
            onclick={() => (showConnForm = false)}
            class="rounded-md border border-border px-3 py-1.5 text-xs font-medium text-muted hover:text-ink"
          >
            Cancel
          </button>
          <button
            type="submit"
            disabled={connSaving}
            class="rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
          >
            {connSaving ? 'Saving…' : editingConnId ? 'Save Changes' : 'Create Connection'}
          </button>
        </div>
      </form>
    {/if}

    <!-- Connections Table -->
    <section class="overflow-hidden rounded-lg border border-border bg-panel">
      {#if loading}
        <div class="space-y-2 p-4">
          <div class="h-10 animate-pulse rounded bg-elevated"></div>
          <div class="h-10 animate-pulse rounded bg-elevated"></div>
        </div>
      {:else if connections.length === 0}
        <div class="px-4 py-10 text-center">
          <p class="text-sm font-medium text-ink">No provider connections configured</p>
          <p class="mt-1 text-xs text-muted">
            Add an OpenAI, Anthropic, Gemini, DeepSeek, Ollama, or custom compatible account to start routing requests.
          </p>
          <button
            type="button"
            onclick={openNewConn}
            class="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
          >
            <Icon name="plus" size={14} />
            <span>Add Connection</span>
          </button>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead class="border-b border-border bg-elevated/60 text-subtle">
              <tr>
                <th class="px-4 py-2.5 font-medium">Connection</th>
                <th class="px-4 py-2.5 font-medium">Provider</th>
                <th class="px-4 py-2.5 font-medium">Auth</th>
                <th class="px-4 py-2.5 text-right font-medium">Priority</th>
                <th class="px-4 py-2.5 font-medium">Status</th>
                <th class="px-4 py-2.5 text-right font-medium">Actions</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each connections as conn (conn.id)}
                {@const cooling = isCoolingDown(conn)}
                <tr class="hover:bg-elevated/40">
                  <td class="px-4 py-3">
                    <div class="font-medium text-ink">{conn.name || conn.provider}</div>
                    {#if conn.defaultModel}
                      <div class="mt-0.5 font-mono text-[11px] text-subtle">
                        default: {conn.defaultModel}
                      </div>
                    {/if}
                    {#if conn.lastError}
                      <div class="mt-0.5 max-w-xs truncate text-[11px] text-danger" title={conn.lastError}>
                        {conn.lastError}
                      </div>
                    {/if}
                  </td>
                  <td class="px-4 py-3 font-mono text-muted">{conn.provider}</td>
                  <td class="px-4 py-3">
                    <span class="rounded bg-elevated px-2 py-0.5 font-mono text-[11px] text-muted">
                      {conn.authType}
                    </span>
                  </td>
                  <td class="px-4 py-3 text-right font-mono text-muted tabular-nums">
                    {conn.priority ?? 1}
                  </td>
                  <td class="px-4 py-3">
                    <div class="flex items-center gap-2">
                      <button
                        type="button"
                        onclick={() => toggleConnActive(conn)}
                        class="inline-flex items-center gap-1.5 rounded-full border px-2 py-0.5 text-[11px] font-medium transition-colors"
                        class:border-success={conn.isActive && !cooling}
                        class:text-success={conn.isActive && !cooling}
                        class:border-warning={conn.isActive && cooling}
                        class:text-warning={conn.isActive && cooling}
                        class:border-border={!conn.isActive}
                        class:text-subtle={!conn.isActive}
                      >
                        <span
                          class="h-1.5 w-1.5 rounded-full"
                          class:bg-success={conn.isActive && !cooling}
                          class:bg-warning={conn.isActive && cooling}
                          class:bg-subtle={!conn.isActive}
                        ></span>
                        {#if !conn.isActive}
                          Disabled
                        {:else if cooling}
                          Cooldown
                        {:else}
                          Active
                        {/if}
                      </button>
                      {#if cooling && conn.rateLimitedUntil}
                        <span class="text-[11px] text-subtle" title={conn.rateLimitedUntil}>
                          until {formatTimestamp(conn.rateLimitedUntil)}
                        </span>
                      {/if}
                    </div>
                  </td>
                  <td class="px-4 py-3 text-right">
                    {#if confirmDeleteConnId === conn.id}
                      <div class="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          onclick={() => removeConnection(conn.id)}
                          class="rounded bg-danger px-2 py-1 text-[11px] font-medium text-white"
                        >
                          Delete
                        </button>
                        <button
                          type="button"
                          onclick={() => (confirmDeleteConnId = null)}
                          class="rounded border border-border px-2 py-1 text-[11px] text-muted hover:text-ink"
                        >
                          Cancel
                        </button>
                      </div>
                    {:else}
                      <div class="inline-flex items-center gap-1">
                        <button
                          type="button"
                          onclick={() => openEditConn(conn)}
                          class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-border-strong hover:text-ink"
                          aria-label={`Edit ${conn.name || conn.provider}`}
                        >
                          <Icon name="edit" size={13} />
                        </button>
                        <button
                          type="button"
                          onclick={() => (confirmDeleteConnId = conn.id)}
                          class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
                          aria-label={`Delete ${conn.name || conn.provider}`}
                        >
                          <Icon name="trash" size={13} />
                        </button>
                      </div>
                    {/if}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {:else}
    <!-- Inline Add / Edit Custom Node Panel -->
    {#if showNodeForm}
      <form
        onsubmit={saveNode}
        class="space-y-4 rounded-lg border border-border-strong bg-panel p-4"
      >
        <div class="flex items-center justify-between">
          <h2 class="text-sm font-semibold text-ink">
            {editingNodeId ? 'Edit Custom Provider Node' : 'Add Custom Provider Node'}
          </h2>
          <button
            type="button"
            onclick={() => (showNodeForm = false)}
            class="text-subtle hover:text-ink"
            aria-label="Close form"
          >
            <Icon name="x" size={16} />
          </button>
        </div>

        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {#if !editingNodeId}
            <div>
              <label for="node-type" class="mb-1 block text-xs font-medium text-muted">
                Protocol Type
              </label>
              <select
                id="node-type"
                value={nodeType}
                onchange={(e) =>
                  handleNodeTypeChange((e.currentTarget as HTMLSelectElement).value as typeof nodeType)}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <option value="openai-compatible">OpenAI Compatible</option>
                <option value="anthropic-compatible">Anthropic Compatible</option>
                <option value="custom-embedding">Custom Embedding</option>
              </select>
            </div>
          {/if}

          {#if nodeType === 'openai-compatible'}
            <div>
              <label for="node-apitype" class="mb-1 block text-xs font-medium text-muted">
                API Endpoint Mode
              </label>
              <select
                id="node-apitype"
                bind:value={nodeApiType}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <option value="chat">Chat Completions (/chat/completions)</option>
                <option value="responses">Responses API (/responses)</option>
              </select>
            </div>
          {/if}

          <div>
            <label for="node-name" class="mb-1 block text-xs font-medium text-muted">Name</label>
            <input
              id="node-name"
              type="text"
              required
              bind:value={nodeName}
              placeholder="e.g. Local vLLM"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            />
          </div>

          <div>
            <label for="node-prefix" class="mb-1 block text-xs font-medium text-muted">
              Model Prefix
            </label>
            <input
              id="node-prefix"
              type="text"
              required
              bind:value={nodePrefix}
              placeholder="e.g. vllm"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>

          <div class="sm:col-span-2">
            <label for="node-baseurl" class="mb-1 block text-xs font-medium text-muted">
              Base URL
            </label>
            <input
              id="node-baseurl"
              type="url"
              required
              bind:value={nodeBaseUrl}
              placeholder="https://api.example.com/v1"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>
        </div>

        <div class="flex items-center justify-end gap-2">
          <button
            type="button"
            onclick={() => (showNodeForm = false)}
            class="rounded-md border border-border px-3 py-1.5 text-xs font-medium text-muted hover:text-ink"
          >
            Cancel
          </button>
          <button
            type="submit"
            disabled={nodeSaving}
            class="rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
          >
            {nodeSaving ? 'Saving…' : editingNodeId ? 'Save Node' : 'Create Node'}
          </button>
        </div>
      </form>
    {/if}

    <!-- Custom Nodes Table -->
    <section class="overflow-hidden rounded-lg border border-border bg-panel">
      {#if loading}
        <div class="space-y-2 p-4">
          <div class="h-10 animate-pulse rounded bg-elevated"></div>
        </div>
      {:else if nodes.length === 0}
        <div class="px-4 py-10 text-center">
          <p class="text-sm font-medium text-ink">No custom provider nodes</p>
          <p class="mt-1 text-xs text-muted">
            Register self-hosted vLLM, LiteLLM, or custom OpenAI/Anthropic-compatible endpoints, then bind API keys in Connections.
          </p>
          <button
            type="button"
            onclick={openNewNode}
            class="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
          >
            <Icon name="plus" size={14} />
            <span>Add Custom Node</span>
          </button>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead class="border-b border-border bg-elevated/60 text-subtle">
              <tr>
                <th class="px-4 py-2.5 font-medium">Name</th>
                <th class="px-4 py-2.5 font-medium">Prefix</th>
                <th class="px-4 py-2.5 font-medium">Protocol</th>
                <th class="px-4 py-2.5 font-medium">Base URL</th>
                <th class="px-4 py-2.5 text-right font-medium">Actions</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each nodes as node (node.id)}
                <tr class="hover:bg-elevated/40">
                  <td class="px-4 py-3 font-medium text-ink">{node.name}</td>
                  <td class="px-4 py-3 font-mono text-accent">{node.prefix}/</td>
                  <td class="px-4 py-3">
                    <span class="rounded bg-elevated px-2 py-0.5 font-mono text-[11px] text-muted">
                      {node.type}{node.apiType ? `:${node.apiType}` : ''}
                    </span>
                  </td>
                  <td class="px-4 py-3 font-mono text-muted">{node.baseUrl}</td>
                  <td class="px-4 py-3 text-right">
                    {#if confirmDeleteNodeId === node.id}
                      <div class="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          onclick={() => removeNode(node.id)}
                          class="rounded bg-danger px-2 py-1 text-[11px] font-medium text-white"
                        >
                          Delete
                        </button>
                        <button
                          type="button"
                          onclick={() => (confirmDeleteNodeId = null)}
                          class="rounded border border-border px-2 py-1 text-[11px] text-muted hover:text-ink"
                        >
                          Cancel
                        </button>
                      </div>
                    {:else}
                      <div class="inline-flex items-center gap-1">
                        <button
                          type="button"
                          onclick={() => openEditNode(node)}
                          class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-border-strong hover:text-ink"
                          aria-label={`Edit ${node.name}`}
                        >
                          <Icon name="edit" size={13} />
                        </button>
                        <button
                          type="button"
                          onclick={() => (confirmDeleteNodeId = node.id)}
                          class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger"
                          aria-label={`Delete ${node.name}`}
                        >
                          <Icon name="trash" size={13} />
                        </button>
                      </div>
                    {/if}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {/if}
</div>
