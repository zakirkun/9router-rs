import type {
  ApiKeyItem,
  AuthStatus,
  Combo,
  ComboPresetItem,
  CustomModelEntry,
  GatewaySettings,
  ModelCatalogItem,
  ProviderConnection,
  ProviderNode,
  ProxyPool,
  PublicStatusResponse,
  RequestDetailRow,
  UsageChartDay,
  UsageRecord,
  UsageStats,
  VersionInfo
} from './types';

export class ApiError extends Error {
  status: number;
  body: Record<string, unknown>;

  constructor(status: number, message: string, body: Record<string, unknown> = {}) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.body = body;
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  if (init.body && !headers.has('content-type')) {
    headers.set('content-type', 'application/json');
  }

  const res = await fetch(path, {
    credentials: 'include',
    ...init,
    headers
  });

  const text = await res.text();
  let data: Record<string, unknown> = {};
  if (text) {
    try {
      data = JSON.parse(text) as Record<string, unknown>;
    } catch {
      data = { raw: text };
    }
  }

  if (!res.ok) {
    const errMsg =
      (typeof data.error === 'string' && data.error) ||
      (typeof (data.error as Record<string, unknown> | undefined)?.message === 'string' &&
        String((data.error as Record<string, unknown>).message)) ||
      `Request failed (${res.status})`;
    throw new ApiError(res.status, errMsg, data);
  }

  return data as unknown as T;
}

export const api = {
  // Public status, health, version & locale
  publicStatus: () => request<PublicStatusResponse>('/api/public/status'),
  health: () => request<{ ok: boolean }>('/api/health'),
  version: () => request<VersionInfo>('/api/version'),
  getLocale: () => request<{ locale: string }>('/api/locale'),
  setLocale: (locale: string) =>
    request<{ success: boolean; locale: string }>('/api/locale', {
      method: 'POST',
      body: JSON.stringify({ locale })
    }),

  // Auth
  authStatus: () => request<AuthStatus>('/api/auth/status'),
  login: (password: string) =>
    request<{ success: boolean; mustChangePassword?: boolean }>('/api/auth/login', {
      method: 'POST',
      body: JSON.stringify({ password })
    }),
  logout: () =>
    request<{ success: boolean }>('/api/auth/logout', {
      method: 'POST'
    }),

  // Settings
  getSettings: () => request<GatewaySettings>('/api/settings'),
  patchSettings: (patch: Record<string, unknown>) =>
    request<GatewaySettings>('/api/settings', {
      method: 'PATCH',
      body: JSON.stringify(patch)
    }),

  // Provider connections
  listProviders: () => request<{ connections: ProviderConnection[] }>('/api/providers'),
  createProvider: (payload: Record<string, unknown>) =>
    request<{ connection: ProviderConnection }>('/api/providers', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  updateProvider: (id: string, payload: Record<string, unknown>) =>
    request<{ connection: ProviderConnection }>(`/api/providers/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload)
    }),
  deleteProvider: (id: string) =>
    request<{ message: string }>(`/api/providers/${encodeURIComponent(id)}`, {
      method: 'DELETE'
    }),
  reorderProviders: (ids: string[]) =>
    request<{ success: boolean; updated: number }>('/api/providers/reorder', {
      method: 'POST',
      body: JSON.stringify({ ids })
    }),
  testProvider: (id: string) =>
    request<{ valid: boolean; error?: string | null; refreshed?: boolean }>(
      `/api/providers/${encodeURIComponent(id)}/test`,
      { method: 'POST' }
    ),
  validateProvider: (payload: Record<string, unknown>) =>
    request<{ valid: boolean; error?: string | null }>('/api/providers/validate', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  testBatch: (mode: string, providerId?: string) =>
    request<{
      mode: string;
      summary: { total: number; passed: number; failed: number };
      results: {
        connectionId: string;
        provider: string;
        connectionName: string;
        valid: boolean;
        latencyMs: number;
        error?: string | null;
      }[];
    }>('/api/providers/test-batch', {
      method: 'POST',
      body: JSON.stringify({ mode, providerId })
    }),
  importOAuthToken: (payload: Record<string, unknown>) =>
    request<{ success: boolean; connection: ProviderConnection }>('/api/oauth/import', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  codexImportToken: (accessToken: string, name?: string) =>
    request<{ success: boolean; connection: Record<string, unknown> }>(
      '/api/oauth/codex/import-token',
      { method: 'POST', body: JSON.stringify({ accessToken, name }) }
    ),
  resetConnectionCooldown: (connectionId: string) =>
    request<{ success: boolean; connectionId: string }>(
      `/api/usage/${encodeURIComponent(connectionId)}/claude-reset`,
      { method: 'POST' }
    ),

  // Model availability, cooldown clearing & live ping
  getAvailability: () =>
    request<{
      models: {
        provider: string;
        model: string;
        status: string;
        until?: string | null;
        remainingMs?: number | null;
        connectionId: string;
        connectionName: string;
        lastError?: string | null;
      }[];
      unavailableCount: number;
    }>('/api/models/availability'),
  clearCooldown: (payload: { provider?: string; model?: string; connectionId?: string }) =>
    request<{ success: boolean; cleared: number }>('/api/models/availability', {
      method: 'POST',
      body: JSON.stringify({ action: 'clearCooldown', ...payload })
    }),
  testModel: (model: string, kind = 'llm') =>
    request<{ ok: boolean; model: string; status: number; latencyMs: number; error?: string | null }>(
      '/api/models/test',
      { method: 'POST', body: JSON.stringify({ model, kind }) }
    ),

  // Live 3-step translator debugger
  translateStep: (step: 1 | 2 | 3, body: Record<string, unknown>) =>
    request<Record<string, unknown>>('/api/translator/translate', {
      method: 'POST',
      body: JSON.stringify({ step, body })
    }),

  // Proxy pools & outbound proxy testing
  listProxyPools: (includeUsage = true) =>
    request<{ proxyPools: ProxyPool[] }>(
      `/api/proxy-pools${includeUsage ? '?includeUsage=true' : ''}`
    ),
  createProxyPool: (payload: Record<string, unknown>) =>
    request<{ proxyPool: ProxyPool }>('/api/proxy-pools', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  updateProxyPool: (id: string, payload: Record<string, unknown>) =>
    request<{ proxyPool: ProxyPool }>(`/api/proxy-pools/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload)
    }),
  deleteProxyPool: (id: string) =>
    request<{ success: boolean }>(`/api/proxy-pools/${encodeURIComponent(id)}`, {
      method: 'DELETE'
    }),
  testProxyPool: (id: string) =>
    request<{ ok: boolean; status: number; error?: string | null; elapsedMs: number }>(
      `/api/proxy-pools/${encodeURIComponent(id)}/test`,
      { method: 'POST' }
    ),
  testOutboundProxy: (proxyUrl: string) =>
    request<{ ok: boolean; status: number; error?: string; elapsedMs?: number }>(
      '/api/settings/proxy-test',
      { method: 'POST', body: JSON.stringify({ proxyUrl }) }
    ),

  // Database export / import
  exportDatabase: (password: string) =>
    request<Record<string, unknown>>('/api/settings/database', {
      headers: { 'x-9r-password': password }
    }),
  importDatabase: (password: string, payload: Record<string, unknown>) =>
    request<{ success: boolean }>('/api/settings/database', {
      method: 'POST',
      body: JSON.stringify({ password, ...payload })
    }),

  // Custom provider nodes
  listNodes: () => request<{ nodes: ProviderNode[] }>('/api/provider-nodes'),
  validateNode: (payload: { baseUrl: string; apiKey?: string; type?: string }) =>
    request<{ valid: boolean; error?: string | null; modelCount?: number }>(
      '/api/provider-nodes/validate',
      { method: 'POST', body: JSON.stringify(payload) }
    ),
  createNode: (payload: Record<string, unknown>) =>
    request<{ node: ProviderNode }>('/api/provider-nodes', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  updateNode: (id: string, payload: Record<string, unknown>) =>
    request<{ node: ProviderNode }>(`/api/provider-nodes/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload)
    }),
  deleteNode: (id: string) =>
    request<{ success: boolean }>(`/api/provider-nodes/${encodeURIComponent(id)}`, {
      method: 'DELETE'
    }),

  // Combos & presets
  listCombos: () => request<{ combos: Combo[] }>('/api/combos'),
  createCombo: (payload: { name: string; models: string[]; kind?: string }) =>
    request<Combo>('/api/combos', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  updateCombo: (id: string, payload: { name?: string; models?: string[] }) =>
    request<Combo>(`/api/combos/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload)
    }),
  deleteCombo: (id: string) =>
    request<{ success: boolean }>(`/api/combos/${encodeURIComponent(id)}`, {
      method: 'DELETE'
    }),
  previewComboPresets: (source: 'claude' | 'cursor') =>
    request<{ source: string; items: ComboPresetItem[]; toCreate: number; toSkip: number }>(
      `/api/combos/presets?source=${encodeURIComponent(source)}`
    ),
  createComboPresets: (source: 'claude' | 'cursor') =>
    request<{ source: string; createdCount: number; skippedCount: number }>(
      '/api/combos/presets',
      { method: 'POST', body: JSON.stringify({ source }) }
    ),

  // API keys
  listKeys: () => request<{ keys: ApiKeyItem[] }>('/api/keys'),
  createKey: (payload: Record<string, unknown>) =>
    request<{ key: string; name: string; id: string; machineId: string }>('/api/keys', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  updateKey: (id: string, payload: Record<string, unknown>) =>
    request<{ key: ApiKeyItem }>(`/api/keys/${encodeURIComponent(id)}`, {
      method: 'PUT',
      body: JSON.stringify(payload)
    }),
  deleteKey: (id: string) =>
    request<{ message: string }>(`/api/keys/${encodeURIComponent(id)}`, {
      method: 'DELETE'
    }),

  // Models & aliases
  listModels: () => request<{ object: string; data: ModelCatalogItem[] }>('/v1/models'),
  listAliases: () => request<{ aliases: Record<string, string> }>('/api/models/alias'),
  setAlias: (alias: string, model: string) =>
    request<{ success: boolean; alias: string; model: string }>('/api/models/alias', {
      method: 'PUT',
      body: JSON.stringify({ alias, model })
    }),
  deleteAlias: (alias: string) =>
    request<{ success: boolean }>(`/api/models/alias?alias=${encodeURIComponent(alias)}`, {
      method: 'DELETE'
    }),
  listCustomModels: () => request<{ models: CustomModelEntry[] }>('/api/models/custom'),
  addCustomModel: (payload: CustomModelEntry) =>
    request<{ success: boolean; added: CustomModelEntry }>('/api/models/custom', {
      method: 'POST',
      body: JSON.stringify(payload)
    }),
  deleteCustomModel: (providerAlias: string, id: string, type = 'llm') =>
    request<{ success: boolean }>(
      `/api/models/custom?providerAlias=${encodeURIComponent(providerAlias)}&id=${encodeURIComponent(id)}&type=${encodeURIComponent(type)}`,
      { method: 'DELETE' }
    ),
  getDisabledModels: () => request<{ disabled: Record<string, string[]> }>('/api/models/disabled'),
  disableModels: (providerAlias: string, ids: string[]) =>
    request<{ success: boolean }>('/api/models/disabled', {
      method: 'POST',
      body: JSON.stringify({ providerAlias, ids })
    }),
  enableModels: (providerAlias: string, id?: string) =>
    request<{ success: boolean }>(
      `/api/models/disabled?providerAlias=${encodeURIComponent(providerAlias)}${id ? `&id=${encodeURIComponent(id)}` : ''}`,
      { method: 'DELETE' }
    ),

  // Usage & observability
  usageHistory: (limit = 150) =>
    request<{ history: UsageRecord[] }>(`/api/usage/history?limit=${limit}`),
  usageStats: (period = '7d') =>
    request<UsageStats>(`/api/usage/stats?period=${encodeURIComponent(period)}`),
  usageChart: (days = 14) =>
    request<{ chart: UsageChartDay[] }>(`/api/usage/chart?days=${days}`),
  usageProviders: () => request<{ providers: string[] }>('/api/usage/providers'),
  usageRequestDetails: (page = 1, pageSize = 25, provider?: string) => {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    if (provider) params.set('provider', provider);
    return request<{
      details: RequestDetailRow[];
      pagination: {
        page: number;
        pageSize: number;
        totalItems: number;
        totalPages: number;
        hasNext: boolean;
        hasPrev: boolean;
      };
    }>(`/api/usage/request-details?${params.toString()}`);
  }
};

export function formatNumber(n: number): string {
  return new Intl.NumberFormat('en-US').format(Math.round(n));
}

export function formatCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

export function formatContext(n?: number | null): string {
  if (!n || n <= 0) return '—';
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n % 1_000_000 === 0 ? 0 : 1)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}k`;
  return String(n);
}

export function formatUsd(n: number): string {
  if (n === 0) return '$0.00';
  if (n < 0.01) return `$${n.toFixed(4)}`;
  return `$${n.toFixed(2)}`;
}

export function formatUptime(seconds: number): string {
  if (seconds < 60) return `${seconds}s`;
  const mins = Math.floor(seconds / 60);
  if (mins < 60) return `${mins}m ${seconds % 60}s`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h ${mins % 60}m`;
  const days = Math.floor(hours / 24);
  return `${days}d ${hours % 24}h`;
}

export function formatRemaining(ms?: number | null): string {
  if (!ms || ms <= 0) return '0s';
  const totalSec = Math.ceil(ms / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  if (m < 60) return s > 0 ? `${m}m ${s}s` : `${m}m`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}

export function formatTimestamp(iso?: string | null): string {
  if (!iso) return '—';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit'
  });
}

export function maskSecret(key: string): string {
  if (key.length <= 14) return '••••••••';
  return `${key.slice(0, 8)}••••${key.slice(-6)}`;
}
