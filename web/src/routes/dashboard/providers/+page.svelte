<script lang="ts">
  import { onMount } from 'svelte';
  import { api, formatTimestamp } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import ProviderIcon from '$lib/components/ProviderIcon.svelte';
  import StatusPill from '$lib/components/StatusPill.svelte';
  import Toggle from '$lib/components/Toggle.svelte';
  import { toasts } from '$lib/stores/toast.svelte';
  import type { ProviderConnection, ProviderNode, ProxyPool } from '$lib/types';

  const POPULAR_PROVIDERS = [
    { id: 'openai', label: 'OpenAI (API Key)' },
    { id: 'anthropic', label: 'Anthropic Claude (API Key)' },
    { id: 'gemini', label: 'Google Gemini (API Key)' },
    { id: 'openrouter', label: 'OpenRouter' },
    { id: 'deepseek', label: 'DeepSeek' },
    { id: 'groq', label: 'Groq' },
    { id: 'xai', label: 'xAI (Grok)' },
    { id: 'mistral', label: 'Mistral' },
    { id: 'fireworks', label: 'Fireworks AI' },
    { id: 'together', label: 'Together AI' },
    { id: 'cerebras', label: 'Cerebras' },
    { id: 'perplexity', label: 'Perplexity' },
    { id: 'bedrock', label: 'AWS Bedrock (SigV4)' },
    { id: 'ollama-local', label: 'Ollama (Local)' },
    { id: 'claude', label: 'Claude Code (OAuth)' },
    { id: 'codex', label: 'OpenAI Codex (OAuth)' },
    { id: 'gemini-cli', label: 'Gemini CLI (OAuth)' }
  ];

  let activeTab = $state<'connections' | 'nodes' | 'pools'>('connections');
  let loading = $state(true);
  let connections = $state<ProviderConnection[]>([]);
  let nodes = $state<ProviderNode[]>([]);
  let proxyPools = $state<ProxyPool[]>([]);

  // Batch test summary
  let batchTesting = $state(false);
  let batchSummary = $state<{
    total: number;
    passed: number;
    failed: number;
  } | null>(null);

  // Add / Edit Connection panel
  let showAddConn = $state(false);
  let connProvider = $state('openai');
  let connCustomProvider = $state('');
  let connName = $state('');
  let connApiKey = $state('');
  let connDefaultModel = $state('');
  let connPriority = $state(1);
  let connProxyEnabled = $state(false);
  let connProxyUrl = $state('');
  let connNoProxy = $state('');
  let savingConn = $state(false);
  let validatingConn = $state(false);
  let testingId = $state<string | null>(null);

  // Edit existing connection
  let editingConn = $state<ProviderConnection | null>(null);
  let editName = $state('');
  let editApiKey = $state('');
  let editPriority = $state(1);
  let editDefaultModel = $state('');
  let editActive = $state(true);
  let editProxyEnabled = $state(false);
  let editProxyUrl = $state('');

  // OAuth / JWT import panel
  let showOAuthImport = $state(false);
  let oauthProvider = $state('codex');
  let oauthName = $state('');
  let oauthAccessToken = $state('');
  let oauthRefreshToken = $state('');
  let oauthEmail = $state('');
  let importingOAuth = $state(false);

  // Custom Node form
  let showAddNode = $state(false);
  let nodeType = $state<'openai-compatible' | 'anthropic-compatible'>('openai-compatible');
  let nodeName = $state('');
  let nodePrefix = $state('');
  let nodeBaseUrl = $state('');
  let nodeApiType = $state<'chat' | 'responses'>('chat');
  let nodeTestKey = $state('');
  let validatingNode = $state(false);
  let savingNode = $state(false);

  // Proxy Pool form
  let showAddPool = $state(false);
  let poolName = $state('');
  let poolUrl = $state('');
  let poolNoProxy = $state('');
  let poolType = $state<'http' | 'vercel' | 'cloudflare' | 'deno' | 'netlify'>('http');
  let poolStrict = $state(false);
  let savingPool = $state(false);
  let testingPoolId = $state<string | null>(null);

  let sortedConnections = $derived(
    [...connections].sort((a, b) => (a.priority ?? 999) - (b.priority ?? 999))
  );

  async function load() {
    loading = true;
    try {
      const [p, n, pp] = await Promise.all([
        api.listProviders(),
        api.listNodes(),
        api.listProxyPools(true).catch(() => ({ proxyPools: [] }))
      ]);
      connections = p.connections ?? [];
      nodes = n.nodes ?? [];
      proxyPools = pp.proxyPools ?? [];
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to load providers');
    } finally {
      loading = false;
    }
  }

  function connStatusKind(conn: ProviderConnection): 'operational' | 'cooldown' | 'degraded' | 'catalog' {
    if (!conn.isActive) return 'catalog';
    if (conn.rateLimitedUntil && Date.parse(conn.rateLimitedUntil) > Date.now()) return 'cooldown';
    if (conn.testStatus === 'error' || conn.testStatus === 'unavailable') return 'degraded';
    return 'operational';
  }

  async function validateNewConnection() {
    const provider = connCustomProvider.trim() || connProvider;
    validatingConn = true;
    try {
      const res = await api.validateProvider({
        provider,
        apiKey: connApiKey.trim() || undefined
      });
      if (res.valid) {
        toasts.success(`Credentials validated for ${provider}`);
      } else {
        toasts.error(res.error || 'Validation failed');
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Validation failed');
    } finally {
      validatingConn = false;
    }
  }

  async function createConnection(e: SubmitEvent) {
    e.preventDefault();
    const provider = connCustomProvider.trim() || connProvider;
    if (!provider) return;
    savingConn = true;
    try {
      await api.createProvider({
        provider,
        name: connName.trim() || undefined,
        apiKey: connApiKey.trim() || undefined,
        defaultModel: connDefaultModel.trim() || undefined,
        priority: Number(connPriority) || 1,
        connectionProxyEnabled: connProxyEnabled,
        connectionProxyUrl: connProxyEnabled ? connProxyUrl.trim() : undefined,
        connectionNoProxy: connProxyEnabled ? connNoProxy.trim() : undefined
      });
      toasts.success(`Added connection for ${provider}`);
      showAddConn = false;
      connName = '';
      connApiKey = '';
      connDefaultModel = '';
      connCustomProvider = '';
      connProxyEnabled = false;
      connProxyUrl = '';
      connNoProxy = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to create connection');
    } finally {
      savingConn = false;
    }
  }

  function startEdit(conn: ProviderConnection) {
    editingConn = conn;
    editName = conn.name ?? '';
    editApiKey = '';
    editPriority = conn.priority ?? 1;
    editDefaultModel = conn.defaultModel ?? '';
    editActive = conn.isActive;
    editProxyEnabled = Boolean(conn.providerSpecificData?.connectionProxyEnabled);
    editProxyUrl = String(conn.providerSpecificData?.connectionProxyUrl ?? '');
  }

  async function saveEdit(e: SubmitEvent) {
    e.preventDefault();
    if (!editingConn) return;
    savingConn = true;
    try {
      const payload: Record<string, unknown> = {
        name: editName.trim(),
        priority: Number(editPriority) || 1,
        defaultModel: editDefaultModel.trim() || null,
        isActive: editActive,
        connectionProxyEnabled: editProxyEnabled,
        connectionProxyUrl: editProxyEnabled ? editProxyUrl.trim() : ''
      };
      if (editApiKey.trim()) payload.apiKey = editApiKey.trim();
      await api.updateProvider(editingConn.id, payload);
      toasts.success('Connection updated');
      editingConn = null;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to update connection');
    } finally {
      savingConn = false;
    }
  }

  async function movePriority(idx: number, delta: -1 | 1) {
    const list = [...sortedConnections];
    const target = idx + delta;
    if (target < 0 || target >= list.length) return;
    const [moved] = list.splice(idx, 1);
    list.splice(target, 0, moved);
    const ids = list.map((c) => c.id);
    try {
      await api.reorderProviders(ids);
      connections = list.map((c, i) => ({ ...c, priority: i + 1 }));
      toasts.success('Updated priority order');
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to reorder');
    }
  }

  async function toggleConnectionActive(conn: ProviderConnection) {
    try {
      await api.updateProvider(conn.id, { isActive: !conn.isActive });
      toasts.info(`${conn.name || conn.provider} ${conn.isActive ? 'paused' : 'enabled'}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to toggle connection');
    }
  }

  async function testConnection(conn: ProviderConnection) {
    testingId = conn.id;
    try {
      const res = await api.testProvider(conn.id);
      if (res.valid) {
        toasts.success(`${conn.name || conn.provider}: reachable`);
      } else {
        toasts.error(`${conn.name || conn.provider}: ${res.error || 'probe failed'}`);
      }
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Probe failed');
    } finally {
      testingId = null;
    }
  }

  async function resetCooldown(conn: ProviderConnection) {
    try {
      await api.resetConnectionCooldown(conn.id);
      toasts.success(`Reset cooldown on ${conn.name || conn.provider}`);
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to reset cooldown');
    }
  }

  async function runBatchTest() {
    batchTesting = true;
    batchSummary = null;
    try {
      const res = await api.testBatch('all');
      batchSummary = res.summary;
      if (res.summary.failed === 0) {
        toasts.success(`All ${res.summary.passed} active connection(s) passed`);
      } else {
        toasts.info(`${res.summary.passed}/${res.summary.total} passed, ${res.summary.failed} failed`);
      }
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Batch test failed');
    } finally {
      batchTesting = false;
    }
  }

  async function removeConnection(conn: ProviderConnection) {
    if (!confirm(`Delete connection "${conn.name || conn.provider}"?`)) return;
    try {
      await api.deleteProvider(conn.id);
      toasts.success('Connection removed');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete connection');
    }
  }

  async function submitOAuthImport(e: SubmitEvent) {
    e.preventDefault();
    if (!oauthAccessToken.trim()) return;
    importingOAuth = true;
    try {
      if (oauthProvider === 'codex') {
        await api.codexImportToken(oauthAccessToken.trim(), oauthName.trim() || undefined);
      } else {
        await api.importOAuthToken({
          provider: oauthProvider,
          name: oauthName.trim() || undefined,
          accessToken: oauthAccessToken.trim(),
          refreshToken: oauthRefreshToken.trim() || undefined,
          email: oauthEmail.trim() || undefined
        });
      }
      toasts.success(`Imported ${oauthProvider} token`);
      showOAuthImport = false;
      oauthName = '';
      oauthAccessToken = '';
      oauthRefreshToken = '';
      oauthEmail = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Token import failed');
    } finally {
      importingOAuth = false;
    }
  }

  async function validateCustomNode() {
    if (!nodeBaseUrl.trim()) return;
    validatingNode = true;
    try {
      const res = await api.validateNode({
        baseUrl: nodeBaseUrl.trim(),
        apiKey: nodeTestKey.trim() || undefined,
        type: nodeType
      });
      if (res.valid) {
        toasts.success(
          res.modelCount ? `Endpoint valid (${res.modelCount} models discovered)` : 'Endpoint reachable'
        );
      } else {
        toasts.error(res.error || 'Endpoint validation failed');
      }
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Validation failed');
    } finally {
      validatingNode = false;
    }
  }

  async function createCustomNode(e: SubmitEvent) {
    e.preventDefault();
    savingNode = true;
    try {
      await api.createNode({
        type: nodeType,
        name: nodeName.trim(),
        prefix: nodePrefix.trim(),
        baseUrl: nodeBaseUrl.trim(),
        apiType: nodeType === 'openai-compatible' ? nodeApiType : undefined
      });
      toasts.success(`Added custom node "${nodeName.trim()}"`);
      showAddNode = false;
      nodeName = '';
      nodePrefix = '';
      nodeBaseUrl = '';
      nodeTestKey = '';
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to create node');
    } finally {
      savingNode = false;
    }
  }

  async function removeNode(node: ProviderNode) {
    if (!confirm(`Delete custom node "${node.name}"?`)) return;
    try {
      await api.deleteNode(node.id);
      toasts.success('Custom node removed');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete node');
    }
  }

  async function createPool(e: SubmitEvent) {
    e.preventDefault();
    savingPool = true;
    try {
      await api.createProxyPool({
        name: poolName.trim(),
        proxyUrl: poolUrl.trim(),
        noProxy: poolNoProxy.trim() || undefined,
        type: poolType,
        strictProxy: poolStrict
      });
      toasts.success(`Created proxy pool "${poolName.trim()}"`);
      showAddPool = false;
      poolName = '';
      poolUrl = '';
      poolNoProxy = '';
      poolStrict = false;
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to create proxy pool');
    } finally {
      savingPool = false;
    }
  }

  async function testPool(pool: ProxyPool) {
    testingPoolId = pool.id;
    try {
      const res = await api.testProxyPool(pool.id);
      if (res.ok) {
        toasts.success(`${pool.name}: HTTP ${res.status} in ${res.elapsedMs}ms`);
      } else {
        toasts.error(`${pool.name}: ${res.error || `HTTP ${res.status}`}`);
      }
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Proxy test failed');
    } finally {
      testingPoolId = null;
    }
  }

  async function removePool(pool: ProxyPool) {
    if (!confirm(`Delete proxy pool "${pool.name}"?`)) return;
    try {
      await api.deleteProxyPool(pool.id);
      toasts.success('Proxy pool removed');
      await load();
    } catch (err) {
      toasts.error(err instanceof Error ? err.message : 'Failed to delete proxy pool');
    }
  }

  onMount(load);
</script>

<svelte:head>
  <title>Providers · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Providers &amp; Upstream Pools</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Manage prioritized API keys, OAuth seats, OpenAI/Anthropic-compatible nodes, and proxy pools.
      </p>
    </div>

    <div class="inline-flex rounded-lg border border-border bg-panel p-0.5 text-xs">
      {#each [
        { id: 'connections', label: `Connections (${connections.length})` },
        { id: 'nodes', label: `Custom Nodes (${nodes.length})` },
        { id: 'pools', label: `Proxy Pools (${proxyPools.length})` }
      ] as tab}
        <button
          type="button"
          class="rounded-md px-3 py-1.5 font-medium transition-colors"
          class:bg-accent={activeTab === tab.id}
          class:text-accent-ink={activeTab === tab.id}
          class:text-subtle={activeTab !== tab.id}
          class:hover:text-ink={activeTab !== tab.id}
          onclick={() => (activeTab = tab.id as 'connections' | 'nodes' | 'pools')}
        >
          {tab.label}
        </button>
      {/each}
    </div>
  </div>

  {#if activeTab === 'connections'}
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex flex-wrap items-center gap-2">
        <button
          type="button"
          class="btn btn-primary btn-sm"
          onclick={() => {
            showAddConn = !showAddConn;
            showOAuthImport = false;
            editingConn = null;
          }}
        >
          <Icon name="plus" size={14} />
          <span>Add Connection</span>
        </button>
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          onclick={() => {
            showOAuthImport = !showOAuthImport;
            showAddConn = false;
            editingConn = null;
          }}
        >
          <Icon name="upload" size={14} />
          <span>Import OAuth / JWT</span>
        </button>
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          disabled={batchTesting || connections.length === 0}
          onclick={runBatchTest}
        >
          <Icon name="zap" size={14} />
          <span>{batchTesting ? 'Testing…' : 'Test All Active'}</span>
        </button>
      </div>

      <button type="button" class="btn btn-secondary btn-sm" disabled={loading} onclick={load}>
        <Icon name="refresh" size={14} class={loading ? 'animate-spin' : ''} />
        <span>Refresh</span>
      </button>
    </div>

    {#if batchSummary}
      <div class="sheet-subtle flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-xs">
        <span>
          Batch probe completed: <strong class="text-success tnum">{batchSummary.passed} passed</strong>,
          <strong class="text-danger tnum">{batchSummary.failed} failed</strong> out of
          <strong class="tnum">{batchSummary.total}</strong> active connections.
        </span>
        <button
          type="button"
          class="text-subtle hover:text-ink"
          onclick={() => (batchSummary = null)}
        >
          Dismiss
        </button>
      </div>
    {/if}

    {#if showAddConn}
      <form class="sheet space-y-4 p-5" onsubmit={createConnection}>
        <div class="flex items-center justify-between border-b border-border pb-3">
          <h2 class="text-sm font-semibold text-ink">New Provider Connection</h2>
          <button
            type="button"
            class="btn btn-ghost btn-sm h-7 w-7 px-0"
            onclick={() => (showAddConn = false)}
          >
            <Icon name="x" size={14} />
          </button>
        </div>

        <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label class="label" for="add-prov">Provider</label>
            <select id="add-prov" class="field" bind:value={connProvider}>
              {#each POPULAR_PROVIDERS as p}
                <option value={p.id}>{p.label}</option>
              {/each}
              {#each nodes as n}
                <option value={n.id}>Custom: {n.name} ({n.prefix})</option>
              {/each}
            </select>
          </div>
          <div>
            <label class="label" for="add-custom-prov">Or Registry Provider ID</label>
            <input
              id="add-custom-prov"
              class="field font-mono"
              placeholder="e.g. moonshot, siliconflow"
              bind:value={connCustomProvider}
            />
          </div>
          <div>
            <label class="label" for="add-name">Connection Label</label>
            <input
              id="add-name"
              class="field"
              placeholder="e.g. Primary Prod Key"
              bind:value={connName}
            />
          </div>
          <div class="sm:col-span-2">
            <label class="label" for="add-key">API Key (or Bedrock accessKeyId:secretAccessKey)</label>
            <input
              id="add-key"
              type="password"
              class="field font-mono"
              placeholder="sk-..."
              bind:value={connApiKey}
            />
          </div>
          <div>
            <label class="label" for="add-priority">Priority (1 = first)</label>
            <input
              id="add-priority"
              type="number"
              min="1"
              class="field font-mono tnum"
              bind:value={connPriority}
            />
          </div>
          <div>
            <label class="label" for="add-model">Default Model (optional)</label>
            <input
              id="add-model"
              class="field font-mono"
              placeholder="e.g. gpt-4o"
              bind:value={connDefaultModel}
            />
          </div>
          <div class="sm:col-span-2">
            <Toggle
              bind:checked={connProxyEnabled}
              label="Per-connection outbound proxy"
              description="Route only this seat through a dedicated HTTP/SOCKS proxy URL"
            />
          </div>
        </div>

        {#if connProxyEnabled}
          <div class="grid gap-4 sm:grid-cols-2">
            <div>
              <label class="label" for="add-proxy-url">Proxy URL</label>
              <input
                id="add-proxy-url"
                class="field font-mono"
                placeholder="http://127.0.0.1:7890"
                bind:value={connProxyUrl}
                required
              />
            </div>
            <div>
              <label class="label" for="add-no-proxy">NO_PROXY hosts (optional)</label>
              <input
                id="add-no-proxy"
                class="field font-mono"
                placeholder="localhost,127.0.0.1"
                bind:value={connNoProxy}
              />
            </div>
          </div>
        {/if}

        <div class="flex flex-wrap items-center justify-end gap-2 border-t border-border pt-3">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            disabled={validatingConn}
            onclick={validateNewConnection}
          >
            <Icon name="shield" size={13} />
            <span>{validatingConn ? 'Validating…' : 'Validate Credentials'}</span>
          </button>
          <button type="submit" class="btn btn-primary btn-sm" disabled={savingConn}>
            <span>{savingConn ? 'Saving…' : 'Save Connection'}</span>
          </button>
        </div>
      </form>
    {/if}

    {#if showOAuthImport}
      <form class="sheet space-y-4 p-5" onsubmit={submitOAuthImport}>
        <div class="flex items-center justify-between border-b border-border pb-3">
          <h2 class="text-sm font-semibold text-ink">Import OAuth / Codex JWT Token</h2>
          <button
            type="button"
            class="btn btn-ghost btn-sm h-7 w-7 px-0"
            onclick={() => (showOAuthImport = false)}
          >
            <Icon name="x" size={14} />
          </button>
        </div>

        <div class="grid gap-4 sm:grid-cols-2">
          <div>
            <label class="label" for="oauth-prov">Provider</label>
            <select id="oauth-prov" class="field" bind:value={oauthProvider}>
              <option value="codex">OpenAI Codex (JWT)</option>
              <option value="claude">Claude Code (OAuth)</option>
              <option value="gemini-cli">Gemini CLI (OAuth)</option>
              <option value="antigravity">Antigravity (OAuth)</option>
              <option value="github">GitHub Copilot (OAuth)</option>
              <option value="qwen">Qwen Code (OAuth)</option>
              <option value="kiro">Kiro (OAuth)</option>
            </select>
          </div>
          <div>
            <label class="label" for="oauth-name">Display Label</label>
            <input id="oauth-name" class="field" placeholder="Seat label" bind:value={oauthName} />
          </div>
          <div class="sm:col-span-2">
            <label class="label" for="oauth-token">Access Token / JWT</label>
            <textarea
              id="oauth-token"
              rows="3"
              class="field font-mono text-xs"
              placeholder="Paste access token or JWT payload"
              bind:value={oauthAccessToken}
              required
            ></textarea>
          </div>
          {#if oauthProvider !== 'codex'}
            <div>
              <label class="label" for="oauth-refresh">Refresh Token (optional)</label>
              <input
                id="oauth-refresh"
                type="password"
                class="field font-mono"
                bind:value={oauthRefreshToken}
              />
            </div>
            <div>
              <label class="label" for="oauth-email">Account Email (optional)</label>
              <input id="oauth-email" class="field" bind:value={oauthEmail} />
            </div>
          {/if}
        </div>

        <div class="flex justify-end gap-2 border-t border-border pt-3">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onclick={() => (showOAuthImport = false)}
          >
            Cancel
          </button>
          <button type="submit" class="btn btn-primary btn-sm" disabled={importingOAuth}>
            {importingOAuth ? 'Importing…' : 'Import Token'}
          </button>
        </div>
      </form>
    {/if}

    {#if editingConn}
      <form class="sheet space-y-4 p-5" onsubmit={saveEdit}>
        <div class="flex items-center justify-between border-b border-border pb-3">
          <h2 class="text-sm font-semibold text-ink">
            Edit Connection — <span class="font-mono">{editingConn.provider}</span>
          </h2>
          <button
            type="button"
            class="btn btn-ghost btn-sm h-7 w-7 px-0"
            onclick={() => (editingConn = null)}
          >
            <Icon name="x" size={14} />
          </button>
        </div>

        <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label class="label" for="edit-name">Label</label>
            <input id="edit-name" class="field" bind:value={editName} />
          </div>
          <div>
            <label class="label" for="edit-prio">Priority</label>
            <input id="edit-prio" type="number" min="1" class="field font-mono" bind:value={editPriority} />
          </div>
          <div>
            <label class="label" for="edit-model">Default Model</label>
            <input id="edit-model" class="field font-mono" bind:value={editDefaultModel} />
          </div>
          {#if editingConn.authType === 'apikey'}
            <div class="sm:col-span-2">
              <label class="label" for="edit-key">Rotate API Key (leave blank to keep current)</label>
              <input
                id="edit-key"
                type="password"
                class="field font-mono"
                placeholder="Enter new key to rotate"
                bind:value={editApiKey}
              />
            </div>
          {/if}
          <div>
            <Toggle bind:checked={editActive} label="Active in routing" />
          </div>
          <div class="sm:col-span-2">
            <Toggle bind:checked={editProxyEnabled} label="Connection proxy enabled" />
          </div>
          {#if editProxyEnabled}
            <div>
              <label class="label" for="edit-proxy">Proxy URL</label>
              <input id="edit-proxy" class="field font-mono" bind:value={editProxyUrl} required />
            </div>
          {/if}
        </div>

        <div class="flex justify-end gap-2 border-t border-border pt-3">
          <button type="button" class="btn btn-secondary btn-sm" onclick={() => (editingConn = null)}>
            Cancel
          </button>
          <button type="submit" class="btn btn-primary btn-sm" disabled={savingConn}>
            {savingConn ? 'Saving…' : 'Save Changes'}
          </button>
        </div>
      </form>
    {/if}

    <section class="sheet overflow-hidden">
      {#if loading}
        <div class="px-6 py-10 text-center text-sm text-subtle">Loading connections…</div>
      {:else if sortedConnections.length === 0}
        <div class="px-6 py-12 text-center">
          <p class="text-sm font-medium text-ink">No provider connections configured</p>
          <p class="mt-1 text-xs text-subtle">
            Add your first API key or import an OAuth seat to start routing traffic through 9Router.
          </p>
          <button
            type="button"
            class="btn btn-primary btn-sm mt-4"
            onclick={() => (showAddConn = true)}
          >
            <Icon name="plus" size={14} />
            <span>Add Connection</span>
          </button>
        </div>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead>
              <tr
                class="border-b border-border bg-panel-subtle/70 text-[11px] font-semibold tracking-wide text-subtle uppercase"
              >
                <th class="w-20 px-4 py-2.5">Order</th>
                <th class="px-3 py-2.5">Provider &amp; Seat</th>
                <th class="hidden px-3 py-2.5 sm:table-cell">Auth</th>
                <th class="px-3 py-2.5">Status</th>
                <th class="px-4 py-2.5 text-right">Actions</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-border">
              {#each sortedConnections as conn, idx (conn.id)}
                {@const kind = connStatusKind(conn)}
                <tr class="hover:bg-panel-subtle/60" class:opacity-60={!conn.isActive}>
                  <td class="px-4 py-3">
                    <div class="inline-flex items-center gap-1">
                      <span class="w-5 font-mono text-subtle tnum">#{idx + 1}</span>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm h-6 w-6 px-0"
                        disabled={idx === 0}
                        onclick={() => movePriority(idx, -1)}
                        aria-label="Move priority up"
                      >
                        <Icon name="arrow-up" size={12} />
                      </button>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm h-6 w-6 px-0"
                        disabled={idx === sortedConnections.length - 1}
                        onclick={() => movePriority(idx, 1)}
                        aria-label="Move priority down"
                      >
                        <Icon name="arrow-down" size={12} />
                      </button>
                    </div>
                  </td>

                  <td class="px-3 py-3">
                    <div class="flex flex-wrap items-center gap-2">
                      <ProviderIcon providerId={conn.provider} label={conn.provider} size={22} />
                      <span class="font-mono text-[13px] font-semibold text-ink">
                        {conn.provider}
                      </span>
                      <span class="text-ink-secondary">{conn.name || conn.email || 'Unnamed seat'}</span>
                    </div>
                    {#if conn.lastError}
                      <div class="mt-0.5 max-w-md truncate font-mono text-[11px] text-danger">
                        {conn.lastError}
                      </div>
                    {:else if conn.defaultModel}
                      <div class="mt-0.5 font-mono text-[11px] text-subtle">
                        Default: {conn.defaultModel}
                      </div>
                    {/if}
                  </td>

                  <td class="hidden px-3 py-3 sm:table-cell">
                    <span class="pill pill-neutral font-mono uppercase">{conn.authType}</span>
                  </td>

                  <td class="px-3 py-3">
                    <StatusPill
                      status={kind}
                      label={!conn.isActive ? 'Paused' : undefined}
                    />
                  </td>

                  <td class="px-4 py-3 text-right">
                    <div class="inline-flex flex-wrap items-center justify-end gap-1.5">
                      {#if kind === 'cooldown' || kind === 'degraded'}
                        <button
                          type="button"
                          class="btn btn-secondary btn-sm"
                          onclick={() => resetCooldown(conn)}
                        >
                          Reset
                        </button>
                      {/if}
                      <button
                        type="button"
                        class="btn btn-secondary btn-sm"
                        disabled={testingId === conn.id}
                        onclick={() => testConnection(conn)}
                      >
                        {testingId === conn.id ? 'Testing…' : 'Test'}
                      </button>
                      <button
                        type="button"
                        class="btn btn-secondary btn-sm"
                        onclick={() => toggleConnectionActive(conn)}
                      >
                        {conn.isActive ? 'Pause' : 'Enable'}
                      </button>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm h-7 w-7 px-0"
                        onclick={() => startEdit(conn)}
                        aria-label="Edit connection"
                      >
                        <Icon name="edit" size={13} />
                      </button>
                      <button
                        type="button"
                        class="btn btn-danger btn-sm h-7 w-7 px-0"
                        onclick={() => removeConnection(conn)}
                        aria-label="Delete connection"
                      >
                        <Icon name="trash" size={13} />
                      </button>
                    </div>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {:else if activeTab === 'nodes'}
    <div class="flex items-center justify-between">
      <button
        type="button"
        class="btn btn-primary btn-sm"
        onclick={() => (showAddNode = !showAddNode)}
      >
        <Icon name="plus" size={14} />
        <span>Add Custom Node</span>
      </button>
      <button type="button" class="btn btn-secondary btn-sm" onclick={load}>
        <Icon name="refresh" size={14} />
        <span>Refresh</span>
      </button>
    </div>

    {#if showAddNode}
      <form class="sheet space-y-4 p-5" onsubmit={createCustomNode}>
        <h2 class="text-sm font-semibold text-ink">New OpenAI / Anthropic Compatible Node</h2>
        <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label class="label" for="node-type">Protocol Type</label>
            <select id="node-type" class="field" bind:value={nodeType}>
              <option value="openai-compatible">OpenAI-Compatible</option>
              <option value="anthropic-compatible">Anthropic-Compatible</option>
            </select>
          </div>
          <div>
            <label class="label" for="node-name">Display Name</label>
            <input id="node-name" class="field" placeholder="e.g. Local vLLM" bind:value={nodeName} required />
          </div>
          <div>
            <label class="label" for="node-prefix">Model Prefix</label>
            <input id="node-prefix" class="field font-mono" placeholder="e.g. vllm" bind:value={nodePrefix} required />
          </div>
          <div class="sm:col-span-2">
            <label class="label" for="node-url">Base URL</label>
            <input
              id="node-url"
              class="field font-mono"
              placeholder="http://127.0.0.1:8000/v1"
              bind:value={nodeBaseUrl}
              required
            />
          </div>
          {#if nodeType === 'openai-compatible'}
            <div>
              <label class="label" for="node-apitype">API Surface</label>
              <select id="node-apitype" class="field" bind:value={nodeApiType}>
                <option value="chat">Chat Completions</option>
                <option value="responses">Responses API</option>
              </select>
            </div>
          {/if}
          <div class="sm:col-span-2">
            <label class="label" for="node-testkey">Optional Key for Endpoint Validation</label>
            <input
              id="node-testkey"
              type="password"
              class="field font-mono"
              placeholder="Used only when clicking Validate"
              bind:value={nodeTestKey}
            />
          </div>
        </div>
        <div class="flex justify-end gap-2 border-t border-border pt-3">
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            disabled={validatingNode || !nodeBaseUrl.trim()}
            onclick={validateCustomNode}
          >
            {validatingNode ? 'Validating…' : 'Validate Endpoint'}
          </button>
          <button type="submit" class="btn btn-primary btn-sm" disabled={savingNode}>
            {savingNode ? 'Saving…' : 'Create Node'}
          </button>
        </div>
      </form>
    {/if}

    <section class="sheet overflow-hidden">
      {#if nodes.length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">
          No custom provider nodes configured. Add any OpenAI or Anthropic compatible base URL here.
        </div>
      {:else}
        <div class="divide-y divide-border">
          {#each nodes as node (node.id)}
            <div class="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-xs">
              <div class="min-w-0">
                <div class="flex items-center gap-2">
                  <ProviderIcon providerId={node.id} label={node.name} size={20} />
                  <span class="font-semibold text-ink">{node.name}</span>
                  <span class="pill pill-accent font-mono">{node.prefix}/*</span>
                  <span class="pill pill-neutral font-mono">{node.type}</span>
                </div>
                <code class="mt-0.5 block truncate font-mono text-[11px] text-subtle">
                  {node.baseUrl}
                </code>
              </div>
              <button
                type="button"
                class="btn btn-danger btn-sm"
                onclick={() => removeNode(node)}
              >
                <Icon name="trash" size={13} />
                <span>Delete</span>
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {:else}
    <div class="flex items-center justify-between">
      <button
        type="button"
        class="btn btn-primary btn-sm"
        onclick={() => (showAddPool = !showAddPool)}
      >
        <Icon name="plus" size={14} />
        <span>Add Proxy Pool</span>
      </button>
      <button type="button" class="btn btn-secondary btn-sm" onclick={load}>
        <Icon name="refresh" size={14} />
        <span>Refresh</span>
      </button>
    </div>

    {#if showAddPool}
      <form class="sheet space-y-4 p-5" onsubmit={createPool}>
        <h2 class="text-sm font-semibold text-ink">New Outbound Proxy Pool</h2>
        <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-3">
          <div>
            <label class="label" for="pool-name">Pool Name</label>
            <input id="pool-name" class="field" placeholder="EU Egress" bind:value={poolName} required />
          </div>
          <div>
            <label class="label" for="pool-type">Type</label>
            <select id="pool-type" class="field" bind:value={poolType}>
              <option value="http">HTTP / HTTPS / SOCKS</option>
              <option value="cloudflare">Cloudflare Worker</option>
              <option value="vercel">Vercel Edge</option>
              <option value="deno">Deno Deploy</option>
              <option value="netlify">Netlify Edge</option>
            </select>
          </div>
          <div>
            <label class="label" for="pool-noproxy">NO_PROXY (optional)</label>
            <input id="pool-noproxy" class="field font-mono" placeholder="localhost,127.0.0.1" bind:value={poolNoProxy} />
          </div>
          <div class="sm:col-span-2">
            <label class="label" for="pool-url">Proxy URL</label>
            <input
              id="pool-url"
              class="field font-mono"
              placeholder="http://user:pass@proxy.example:8080"
              bind:value={poolUrl}
              required
            />
          </div>
          <div>
            <Toggle bind:checked={poolStrict} label="Strict proxy (fail closed)" />
          </div>
        </div>
        <div class="flex justify-end gap-2 border-t border-border pt-3">
          <button type="button" class="btn btn-secondary btn-sm" onclick={() => (showAddPool = false)}>
            Cancel
          </button>
          <button type="submit" class="btn btn-primary btn-sm" disabled={savingPool}>
            {savingPool ? 'Creating…' : 'Create Pool'}
          </button>
        </div>
      </form>
    {/if}

    <section class="sheet overflow-hidden">
      {#if proxyPools.length === 0}
        <div class="px-6 py-10 text-center text-sm text-subtle">
          No proxy pools defined. Bind pools to connections or configure a global proxy in Settings.
        </div>
      {:else}
        <div class="divide-y divide-border">
          {#each proxyPools as pool (pool.id)}
            <div class="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-xs">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-2">
                  <span class="font-semibold text-ink">{pool.name}</span>
                  <span class="pill pill-neutral font-mono uppercase">{pool.type}</span>
                  <StatusPill
                    status={pool.testStatus === 'active'
                      ? 'operational'
                      : pool.testStatus === 'error'
                        ? 'degraded'
                        : 'catalog'}
                    label={pool.testStatus || 'untested'}
                  />
                  {#if pool.boundConnectionCount}
                    <span class="text-subtle tnum">{pool.boundConnectionCount} bound</span>
                  {/if}
                </div>
                <code class="mt-0.5 block truncate font-mono text-[11px] text-subtle">
                  {pool.proxyUrl}
                </code>
                {#if pool.lastTestedAt}
                  <div class="mt-0.5 text-[11px] text-subtle">
                    Last tested {formatTimestamp(pool.lastTestedAt)}
                  </div>
                {/if}
              </div>
              <div class="flex items-center gap-2">
                <button
                  type="button"
                  class="btn btn-secondary btn-sm"
                  disabled={testingPoolId === pool.id}
                  onclick={() => testPool(pool)}
                >
                  {testingPoolId === pool.id ? 'Testing…' : 'Test'}
                </button>
                <button
                  type="button"
                  class="btn btn-danger btn-sm"
                  onclick={() => removePool(pool)}
                >
                  <Icon name="trash" size={13} />
                </button>
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {/if}
</div>
