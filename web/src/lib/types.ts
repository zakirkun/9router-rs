export interface AuthStatus {
  requireLogin: boolean;
  authMode: string;
  ssoType: string;
  oidcConfigured: boolean;
  oidcLoginLabel: string;
  samlConfigured: boolean;
  samlLoginLabel: string;
  hasPassword: boolean;
  displayName: string;
  loginMethod: string;
  authenticated: boolean;
}

export interface VersionInfo {
  currentVersion: string;
  latestVersion: string | null;
  hasUpdate: boolean;
}

export interface ProviderSpecificData {
  prefix?: string;
  apiType?: string;
  baseUrl?: string;
  nodeName?: string;
  connectionProxyEnabled?: boolean;
  connectionProxyUrl?: string;
  connectionNoProxy?: string;
  [key: string]: unknown;
}

export interface ProviderConnection {
  id: string;
  provider: string;
  authType: string;
  name?: string;
  email?: string;
  priority?: number;
  globalPriority?: number;
  defaultModel?: string;
  isActive: boolean;
  testStatus?: string;
  lastError?: string | null;
  lastErrorAt?: string | null;
  rateLimitedUntil?: string | null;
  errorCode?: string | number | null;
  createdAt?: string;
  updatedAt?: string;
  providerSpecificData?: ProviderSpecificData;
}

export interface ProviderNode {
  id: string;
  type: 'openai-compatible' | 'anthropic-compatible' | 'custom-embedding' | string;
  name: string;
  prefix: string;
  apiType?: 'chat' | 'responses' | string;
  baseUrl: string;
  createdAt?: string;
  updatedAt?: string;
}

export interface Combo {
  id: string;
  name: string;
  models: string[];
  kind?: string | null;
  createdAt?: string;
  updatedAt?: string;
}

export interface KeyAccess {
  restricted: boolean;
  allow: string[];
}

export interface KeyLimit {
  type: 'usd' | 'tokens';
  value: number;
  reset: 'never' | 'daily' | 'weekly' | 'monthly';
}

export interface KeyLimitStatus {
  expired: boolean;
  expiresAt?: string | null;
  limit: KeyLimit | null;
  used?: number;
  ratio?: number;
  blocked?: boolean;
  resetsAt?: string | null;
}

export interface ApiKeyItem {
  id: string;
  key: string;
  name?: string | null;
  note?: string | null;
  machineId?: string | null;
  isActive: boolean;
  createdAt: string;
  access: KeyAccess;
  limit?: KeyLimit | null;
  expiresAt?: string | null;
  limitStatus?: KeyLimitStatus | null;
}

export interface ModelCatalogItem {
  id: string;
  object?: string;
  owned_by?: string;
  capabilities?: Record<string, unknown>;
  context_length?: number;
  max_completion_tokens?: number;
  kind?: string;
}

export interface UsageRecord {
  timestamp: string;
  provider?: string | null;
  model?: string | null;
  connectionId?: string | null;
  apiKey?: string | null;
  endpoint?: string | null;
  promptTokens: number;
  completionTokens: number;
  cost: number;
  status?: string | null;
  tokens?: Record<string, unknown>;
}

export interface GatewaySettings {
  requireLogin?: boolean;
  requireApiKey?: boolean;
  ccFilterNaming?: boolean;
  fallbackStrategy?: 'fill-first' | 'round-robin' | string;
  stickyRoundRobinLimit?: number;
  comboStrategy?: 'priority' | 'round-robin' | string;
  comboStickyRoundRobinLimit?: number;
  customPromptEnabled?: boolean;
  customPrompt?: string;
  hasPassword?: boolean;
  enableRequestLogs?: boolean;
  enableTranslator?: boolean;
  oidcConfigured?: boolean;
  [key: string]: unknown;
}
