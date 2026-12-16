import type {
  ApiKeyItem,
  AuthStatus,
  Combo,
  GatewaySettings,
  ModelCatalogItem,
  ProviderConnection,
  ProviderNode,
  UsageRecord,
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
  // Health & version
  health: () => request<{ ok: boolean }>('/api/health'),
  version: () => request<VersionInfo>('/api/version'),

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

  // Custom provider nodes
  listNodes: () => request<{ nodes: ProviderNode[] }>('/api/provider-nodes'),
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

  // Combos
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

  // Usage
  usageHistory: (limit = 150) =>
    request<{ history: UsageRecord[] }>(`/api/usage/history?limit=${limit}`)
};

export function formatNumber(n: number): string {
  return new Intl.NumberFormat('en-US').format(Math.round(n));
}

export function formatCompact(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

export function formatUsd(n: number): string {
  if (n === 0) return '$0.00';
  if (n < 0.01) return `$${n.toFixed(4)}`;
  return `$${n.toFixed(2)}`;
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
