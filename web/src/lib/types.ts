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

export type PublicModelStatusKind = 'operational' | 'cooldown' | 'degraded' | 'catalog';

export interface PublicProviderStatus {
  id: string;
  alias: string;
  name: string;
  /** Rust-resolved brand mark (`/providers/{id}.png|svg`) or null. */
  icon?: string | null;
  status: PublicModelStatusKind;
  healthySlots: number;
  cooldownSlots: number;
  degradedSlots: number;
  modelCount: number;
}

export interface PublicModelCapabilities {
  vision: boolean;
  pdf: boolean;
  audioInput: boolean;
  videoInput: boolean;
  tools: boolean;
  reasoning: boolean;
}

export interface PublicModelItem {
  id: string;
  shortId: string;
  provider: string;
  providerName: string;
  /** Serving provider's brand mark resolved by the Rust gateway. */
  providerIcon?: string | null;
  /** Model-family mark (e.g. Claude via OpenRouter) or provider mark. */
  icon?: string | null;
  ownedBy: string;
  isCombo: boolean;
  comboMembers: string[];
  status: PublicModelStatusKind;
  cooldownUntil: string | null;
  remainingMs: number | null;
  contextLength: number | null;
  maxOutput: number | null;
  capabilities: PublicModelCapabilities;
}

export interface PublicEndpointInfo {
  protocol: string;
  method: string;
  path: string;
}

export interface PublicStatusResponse {
  ok: boolean;
  version: string;
  engine: string;
  startedAt: string;
  uptimeSeconds: number;
  gatewayStatus: 'operational' | 'partial' | 'degraded' | 'unconfigured';
  configured: boolean;
  requireLogin: boolean;
  summary: {
    totalModels: number;
    operationalModels: number;
    cooldownModels: number;
    degradedModels: number;
    catalogModels: number;
    activeProviders: number;
    catalogProviders: number;
    totalCombos: number;
  };
  providers: PublicProviderStatus[];
  models: PublicModelItem[];
  endpoints: PublicEndpointInfo[];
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

export interface ComboPresetItem {
  name: string;
  models: string[];
  exists: boolean;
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

export interface UsageChartDay {
  date: string;
  requests: number;
  promptTokens: number;
  completionTokens: number;
  cachedTokens?: number;
  cost: number;
}

export interface GatewaySettings {
  requireLogin?: boolean;
  requireApiKey?: boolean;
  ccFilterNaming?: boolean;
  fallbackStrategy?: 'fill-first' | 'round-robin' | string;
  stickyRoundRobinLimit?: number;
  comboStrategy?: 'fallback' | 'priority' | 'round-robin' | 'smart' | 'fusion' | string;
  comboStickyRoundRobinLimit?: number;
  comboStrategies?: Record<string, string>;
  customPromptEnabled?: boolean;
  customPrompt?: string;
  outboundProxyEnabled?: boolean;
  outboundProxyUrl?: string;
  outboundNoProxy?: string;
  enableObservability?: boolean;
  observabilityMaxRecords?: number;
  hasPassword?: boolean;
  enableRequestLogs?: boolean;
  enableTranslator?: boolean;
  oidcConfigured?: boolean;
  capacityAdapterEnabled?: boolean;
  locale?: string;
  [key: string]: unknown;
}

export interface ProxyPool {
  id: string;
  name: string;
  proxyUrl: string;
  noProxy?: string;
  type: 'http' | 'vercel' | 'cloudflare' | 'deno' | 'netlify' | string;
  isActive: boolean;
  strictProxy?: boolean;
  testStatus?: string | null;
  lastTestedAt?: string | null;
  lastError?: string | null;
  boundConnectionCount?: number;
  createdAt?: string;
  updatedAt?: string;
}

export interface CustomModelEntry {
  providerAlias: string;
  id: string;
  type?: string;
  name?: string;
  upstreamModelId?: string;
}

export interface UsageStats {
  period: string;
  totalRequests: number;
  totalRequestsLifetime: number;
  totalPromptTokens: number;
  totalCompletionTokens: number;
  totalCachedTokens: number;
  totalTokens: number;
  totalCost: number;
  byProvider: Record<
    string,
    { requests: number; promptTokens: number; completionTokens: number; cachedTokens: number; cost: number }
  >;
}

export interface RequestDetailRow {
  id: string;
  timestamp: string;
  provider?: string | null;
  model?: string | null;
  connectionId?: string | null;
  status?: string | null;
  latency?: Record<string, unknown>;
  tokens?: Record<string, unknown>;
}
