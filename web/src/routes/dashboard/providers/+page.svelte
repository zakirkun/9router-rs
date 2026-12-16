<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError, formatTimestamp } from '$lib/api';
  import { BUILTIN_PROVIDERS } from '$lib/providers';
  import type { ProviderConnection, ProviderNode } from '$lib/types';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  let tab = $state<'connections' | 'nodes' | 'pools'>('connections');
  let loading = $state(true);
  let connections = $state<ProviderConnection[]>([]);
  let nodes = $state<ProviderNode[]>([]);
  let pools = $state<import('$lib/types').ProxyPool[]>([]);
  let testingConnId = $state<string | null>(null);
  let testingPoolId = $state<string | null>(null);
  let batchTesting = $state(false);

  // OAuth / token import form state
  let showImportForm = $state(false);
  let importProvider = $state('codex');
  let importName = $state('');
  let importAccessToken = $state('');
  let importRefreshToken = $state('');
  let importProjectId = $state('');
  let importSaving = $state(false);

  // Connection form state
  let showConnForm = $state(false);
  let editingConnId = $state<string | null>(null);
  let connProvider = $state('openai');
  let connCustomProvider = $state('');
  let connName = $state('');
  let connApiKey = $state('');
  let connPriority = $state('1');
  let connDefaultModel = $state('');
  let connProxyPoolId = $state('');
  let connProxyEnabled = $state(false);
  let connProxyUrl = $state('');
  let connNoProxy = $state('');
  let connSaving = $state(false);
  let confirmDeleteConnId = $state<string | null>(null);

  // Proxy pool form state
  let showPoolForm = $state(false);
  let editingPoolId = $state<string | null>(null);
  let poolName = $state('');
  let poolType = $state<'http' | 'vercel' | 'cloudflare' | 'deno' | 'netlify'>('http');
  let poolUrl = $state('');
  let poolNoProxy = $state('');
  let poolStrict = $state(false);
  let poolSaving = $state(false);
  let confirmDeletePoolId = $state<string | null>(null);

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
      const [pRes, nRes, poolRes] = await Promise.all([
        api.listProviders(),
        api.listNodes(),
        api.listProxyPools(true).catch(() => ({ proxyPools: [] }))
      ]);
      connections = pRes.connections;
      nodes = nRes.nodes;
      pools = poolRes.proxyPools;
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
    connProxyPoolId = '';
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
    connProxyPoolId = String(psd.proxyPoolId || '');
    connProxyEnabled = Boolean(psd.connectionProxyEnabled);
    connProxyUrl = String(psd.connectionProxyUrl || '');
    connNoProxy = String(psd.connectionNoProxy || '');
    showConnForm = true;
  }

  async function testConnection(c: ProviderConnection) {
    if (testingConnId) return;
    testingConnId = c.id;
    try {
      const res = await api.testProvider(c.id);
      if (res.valid) {
        toasts.success(`${c.name || c.provider} verified`);
      } else {
        toasts.error(res.error || 'Connection test failed');
      }
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Connection test failed');
    } finally {
      testingConnId = null;
    }
  }

  function openNewPool() {
    editingPoolId = null;
    poolName = '';
    poolType = 'http';
    poolUrl = '';
    poolNoProxy = '';
    poolStrict = false;
    showPoolForm = true;
  }

  function openEditPool(p: import('$lib/types').ProxyPool) {
    editingPoolId = p.id;
    poolName = p.name;
    poolType = (p.type as typeof poolType) || 'http';
    poolUrl = p.proxyUrl;
    poolNoProxy = p.noProxy || '';
    poolStrict = Boolean(p.strictProxy);
    showPoolForm = true;
  }

  async function savePool(e: SubmitEvent) {
    e.preventDefault();
    if (poolSaving) return;
    poolSaving = true;
    try {
      const payload = {
        name: poolName.trim(),
        type: poolType,
        proxyUrl: poolUrl.trim(),
        noProxy: poolNoProxy.trim(),
        strictProxy: poolStrict
      };
      if (editingPoolId) {
        await api.updateProxyPool(editingPoolId, payload);
        toasts.success('Proxy pool updated');
      } else {
        await api.createProxyPool(payload);
        toasts.success('Proxy pool created');
      }
      showPoolForm = false;
      editingPoolId = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to save proxy pool');
    } finally {
      poolSaving = false;
    }
  }

  async function removePool(id: string) {
    try {
      await api.deleteProxyPool(id);
      confirmDeletePoolId = null;
      toasts.success('Proxy pool deleted');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete proxy pool');
    }
  }

  async function runPoolTest(p: import('$lib/types').ProxyPool) {
    if (testingPoolId) return;
    testingPoolId = p.id;
    try {
      const res = await api.testProxyPool(p.id);
      if (res.ok) {
        toasts.success(`Proxy "${p.name}" ok (${res.elapsedMs}ms)`);
      } else {
        toasts.error(res.error || `Proxy returned HTTP ${res.status}`);
      }
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Proxy test failed');
    } finally {
      testingPoolId = null;
    }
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
          connectionNoProxy: connNoProxy.trim(),
          providerSpecificData: { proxyPoolId: connProxyPoolId.trim() || '' }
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
          connectionNoProxy: connNoProxy.trim(),
          providerSpecificData: connProxyPoolId.trim()
            ? { proxyPoolId: connProxyPoolId.trim() }
            : {}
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

  async function runBatchTest() {
    if (batchTesting) return;
    batchTesting = true;
    try {
      const res = await api.testBatch('all');
      toasts.success(
        `Batch test finished: ${res.summary.passed}/${res.summary.total} passed`
      );
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Batch test failed');
    } finally {
      batchTesting = false;
    }
  }

  async function saveImportedToken(e: SubmitEvent) {
    e.preventDefault();
    if (importSaving) return;
    importSaving = true;
    try {
      if (importProvider === 'codex' && !importRefreshToken.trim()) {
        await api.codexImportToken(importAccessToken.trim(), importName.trim() || undefined);
      } else {
        await api.importOAuthToken({
          provider: importProvider,
          name: importName.trim() || undefined,
          accessToken: importAccessToken.trim() || undefined,
          refreshToken: importRefreshToken.trim() || undefined,
          projectId: importProjectId.trim() || undefined
        });
      }
      toasts.success(`Imported ${importProvider} token`);
      showImportForm = false;
      importName = '';
      importAccessToken = '';
      importRefreshToken = '';
      importProjectId = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Token import failed');
    } finally {
      importSaving = false;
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
          onclick={runBatchTest}
          disabled={batchTesting || connections.length === 0}
          class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel px-3 py-1.5 text-xs font-medium text-muted transition-colors hover:border-border-strong hover:text-ink disabled:opacity-50"
        >
          <Icon name="refresh" size={14} />
          <span>{batchTesting ? 'Testing…' : 'Test All'}</span>
        </button>
        <button
          type="button"
          onclick={() => (showImportForm = !showImportForm)}
          class="inline-flex items-center gap-1.5 rounded-md border border-border bg-panel px-3 py-1.5 text-xs font-medium text-muted transition-colors hover:border-border-strong hover:text-ink"
        >
          <Icon name="key" size={14} />
          <span>Import Token</span>
        </button>
        <button
          type="button"
          onclick={openNewConn}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Add Connection</span>
        </button>
      {:else if tab === 'nodes'}
        <button
          type="button"
          onclick={openNewNode}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Add Custom Node</span>
        </button>
      {:else}
        <button
          type="button"
          onclick={openNewPool}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white transition-colors hover:bg-accent-hover"
        >
          <Icon name="plus" size={14} />
          <span>Add Proxy Pool</span>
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
    <button
      type="button"
      onclick={() => (tab = 'pools')}
      class="border-b-2 px-3 py-2 text-sm font-medium transition-colors"
      class:border-accent={tab === 'pools'}
      class:text-ink={tab === 'pools'}
      class:border-transparent={tab !== 'pools'}
      class:text-muted={tab !== 'pools'}
    >
      Proxy Pools
      <span class="ml-1.5 font-mono text-xs text-subtle tabular-nums">{pools.length}</span>
    </button>
  </div>

  {#if tab === 'connections'}
    {#if showImportForm}
      <form
        onsubmit={saveImportedToken}
        class="space-y-4 rounded-lg border border-border-strong bg-panel p-4"
      >
        <div class="flex items-center justify-between">
          <div>
            <h2 class="text-sm font-semibold text-ink">Import OAuth / Access Token</h2>
            <p class="mt-0.5 text-xs text-muted">
              Import existing ChatGPT/Codex JWT tokens, Claude/Gemini OAuth tokens, or Kiro/GitHub credentials.
            </p>
          </div>
          <button
            type="button"
            onclick={() => (showImportForm = false)}
            class="text-subtle hover:text-ink"
            aria-label="Close import form"
          >
            <Icon name="x" size={16} />
          </button>
        </div>

        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label for="import-provider" class="mb-1 block text-xs font-medium text-muted">
              Provider
            </label>
            <select
              id="import-provider"
              bind:value={importProvider}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-xs text-ink"
            >
              <option value="codex">Codex (ChatGPT)</option>
              <option value="claude">Claude (OAuth)</option>
              <option value="gemini-cli">Gemini CLI</option>
              <option value="antigravity">Antigravity</option>
              <option value="github">GitHub Copilot</option>
              <option value="kiro">Kiro</option>
              <option value="cursor">Cursor</option>
              <option value="iflow">iFlow</option>
              <option value="zed">Zed</option>
            </select>
          </div>

          <div>
            <label for="import-name" class="mb-1 block text-xs font-medium text-muted">
              Display Name (optional)
            </label>
            <input
              id="import-name"
              type="text"
              bind:value={importName}
              placeholder="e.g. Work Account"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-xs text-ink"
            />
          </div>

          <div>
            <label for="import-project" class="mb-1 block text-xs font-medium text-muted">
              Project ID (optional, Google)
            </label>
            <input
              id="import-project"
              type="text"
              bind:value={importProjectId}
              placeholder="gcp-project-id"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
            />
          </div>
        </div>

        <div class="grid gap-3 sm:grid-cols-2">
          <div>
            <label for="import-access" class="mb-1 block text-xs font-medium text-muted">
              Access Token / JWT
            </label>
            <input
              id="import-access"
              type="password"
              required
              bind:value={importAccessToken}
              placeholder="Paste access token…"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
            />
          </div>
          <div>
            <label for="import-refresh" class="mb-1 block text-xs font-medium text-muted">
              Refresh Token (optional)
            </label>
            <input
              id="import-refresh"
              type="password"
              bind:value={importRefreshToken}
              placeholder="Paste refresh token for background renewal…"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-xs text-ink"
            />
          </div>
        </div>

        <div class="flex justify-end gap-2">
          <button
            type="button"
            onclick={() => (showImportForm = false)}
            class="rounded-md border border-border px-3 py-1.5 text-xs font-medium text-muted hover:text-ink"
          >
            Cancel
          </button>
          <button
            type="submit"
            disabled={importSaving}
            class="rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
          >
            {importSaving ? 'Importing…' : 'Import Token'}
          </button>
        </div>
      </form>
    {/if}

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

        <div class="border-t border-border pt-3 space-y-3">
          {#if pools.length > 0}
            <div class="max-w-sm">
              <label for="conn-proxy-pool" class="mb-1 block text-xs font-medium text-muted">
                Bind Proxy Pool (optional)
              </label>
              <select
                id="conn-proxy-pool"
                bind:value={connProxyPoolId}
                class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
              >
                <option value="">None (use direct or global proxy)</option>
                {#each pools as pool (pool.id)}
                  <option value={pool.id}>{pool.name} ({pool.type})</option>
                {/each}
              </select>
            </div>
          {/if}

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
                          disabled={testingConnId === conn.id}
                          onclick={() => testConnection(conn)}
                          class="inline-flex h-7 items-center gap-1 rounded border border-border px-2 text-[11px] font-medium text-muted hover:border-border-strong hover:text-ink disabled:opacity-50"
                          title="Test upstream connection"
                        >
                          {testingConnId === conn.id ? 'Testing…' : 'Test'}
                        </button>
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
  {:else if tab === 'nodes'}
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
  {:else}
    <!-- Proxy Pools Tab -->
    {#if showPoolForm}
      <form onsubmit={savePool} class="space-y-4 rounded-lg border border-border-strong bg-panel p-4">
        <div class="flex items-center justify-between">
          <h2 class="text-sm font-semibold text-ink">
            {editingPoolId ? 'Edit Proxy Pool' : 'Add Proxy Pool'}
          </h2>
          <button type="button" onclick={() => (showPoolForm = false)} class="text-subtle hover:text-ink">
            <Icon name="x" size={16} />
          </button>
        </div>

        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label for="pool-name" class="mb-1 block text-xs font-medium text-muted">Name</label>
            <input
              id="pool-name"
              type="text"
              required
              bind:value={poolName}
              placeholder="e.g. US Residential Proxy"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            />
          </div>
          <div>
            <label for="pool-type" class="mb-1 block text-xs font-medium text-muted">Type</label>
            <select
              id="pool-type"
              bind:value={poolType}
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 text-sm text-ink"
            >
              <option value="http">HTTP / HTTPS / SOCKS</option>
              <option value="cloudflare">Cloudflare Relay</option>
              <option value="vercel">Vercel Relay</option>
              <option value="deno">Deno Relay</option>
              <option value="netlify">Netlify Relay</option>
            </select>
          </div>
          <div>
            <label for="pool-url" class="mb-1 block text-xs font-medium text-muted">Proxy / Relay URL</label>
            <input
              id="pool-url"
              type="url"
              required
              bind:value={poolUrl}
              placeholder="http://127.0.0.1:7890"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>
          <div class="sm:col-span-2">
            <label for="pool-noproxy" class="mb-1 block text-xs font-medium text-muted">No-Proxy Hosts</label>
            <input
              id="pool-noproxy"
              type="text"
              bind:value={poolNoProxy}
              placeholder="localhost,127.0.0.1"
              class="w-full rounded-md border border-border bg-canvas px-2.5 py-2 font-mono text-sm text-ink"
            />
          </div>
          <div class="flex items-end pb-2">
            <label class="inline-flex cursor-pointer items-center gap-2 text-xs font-medium text-muted">
              <input type="checkbox" bind:checked={poolStrict} class="rounded border-border" />
              <span>Strict proxy (never leak direct IP)</span>
            </label>
          </div>
        </div>

        <div class="flex justify-end gap-2">
          <button type="button" onclick={() => (showPoolForm = false)} class="rounded-md border border-border px-3 py-1.5 text-xs font-medium text-muted hover:text-ink">Cancel</button>
          <button type="submit" disabled={poolSaving} class="rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50">
            {poolSaving ? 'Saving…' : editingPoolId ? 'Save Pool' : 'Create Pool'}
          </button>
        </div>
      </form>
    {/if}

    <section class="overflow-hidden rounded-lg border border-border bg-panel">
      {#if pools.length === 0}
        <div class="px-4 py-10 text-center">
          <p class="text-sm font-medium text-ink">No proxy pools configured</p>
          <p class="mt-1 text-xs text-muted">
            Create reusable HTTP/SOCKS or edge relay proxy pools and bind them to provider connections.
          </p>
          <button
            type="button"
            onclick={openNewPool}
            class="mt-4 inline-flex items-center gap-1.5 rounded-md bg-accent px-3.5 py-1.5 text-xs font-medium text-white hover:bg-accent-hover"
          >
            <Icon name="plus" size={14} />
            <span>Add Proxy Pool</span>
          </button>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead class="border-b border-border bg-elevated/60 text-subtle">
              <tr>
                <th class="px-4 py-2.5 font-medium">Pool</th>
                <th class="px-4 py-2.5 font-medium">Type</th>
                <th class="px-4 py-2.5 font-medium">URL</th>
                <th class="px-4 py-2.5 text-right font-medium">Bound</th>
                <th class="px-4 py-2.5 font-medium">Status</th>
                <th class="px-4 py-2.5 text-right font-medium">Actions</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each pools as pool (pool.id)}
                <tr class="hover:bg-elevated/40">
                  <td class="px-4 py-3">
                    <div class="font-medium text-ink">{pool.name}</div>
                    {#if pool.strictProxy}
                      <span class="mt-0.5 inline-block rounded border border-warning/40 px-1.5 py-0.5 text-[10px] text-warning">strict</span>
                    {/if}
                  </td>
                  <td class="px-4 py-3 font-mono text-muted">{pool.type}</td>
                  <td class="px-4 py-3 font-mono text-muted">{pool.proxyUrl}</td>
                  <td class="px-4 py-3 text-right font-mono text-muted tabular-nums">{pool.boundConnectionCount ?? 0}</td>
                  <td class="px-4 py-3">
                    <span
                      class="rounded-full border px-2 py-0.5 text-[11px] font-medium"
                      class:border-success={pool.isActive}
                      class:text-success={pool.isActive}
                      class:border-border={!pool.isActive}
                      class:text-subtle={!pool.isActive}
                    >
                      {pool.testStatus || (pool.isActive ? 'active' : 'disabled')}
                    </span>
                  </td>
                  <td class="px-4 py-3 text-right">
                    {#if confirmDeletePoolId === pool.id}
                      <div class="inline-flex items-center gap-1.5">
                        <button type="button" onclick={() => removePool(pool.id)} class="rounded bg-danger px-2 py-1 text-[11px] font-medium text-white">Delete</button>
                        <button type="button" onclick={() => (confirmDeletePoolId = null)} class="rounded border border-border px-2 py-1 text-[11px] text-muted">Cancel</button>
                      </div>
                    {:else}
                      <div class="inline-flex items-center gap-1">
                        <button
                          type="button"
                          disabled={testingPoolId === pool.id}
                          onclick={() => runPoolTest(pool)}
                          class="inline-flex h-7 items-center rounded border border-border px-2 text-[11px] font-medium text-muted hover:text-ink disabled:opacity-50"
                        >
                          {testingPoolId === pool.id ? 'Testing…' : 'Test'}
                        </button>
                        <button type="button" onclick={() => openEditPool(pool)} class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:text-ink" aria-label={`Edit ${pool.name}`}>
                          <Icon name="edit" size={13} />
                        </button>
                        <button type="button" onclick={() => (confirmDeletePoolId = pool.id)} class="inline-flex h-7 w-7 items-center justify-center rounded border border-border text-muted hover:border-danger hover:text-danger" aria-label={`Delete ${pool.name}`}>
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
