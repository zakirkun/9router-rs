// Provider & model brand icon paths under `/providers` (reference `public/providers/*`,
// embedded into the Rust binary). Port of `src/shared/utils/providerIcon.js` plus the
// compatible-node marks from `providers/page.js#getHeaderIconPath`. The Rust gateway
// resolves the same mapping server-side for `/api/public/status` (`src/server/icons.rs`).

const ICON_ALIASES: Record<string, string> = {
  'perplexity-agent': 'perplexity',
  'gitlab-duo': 'gitlab',
  'vercel-ai-gateway': 'vercel',
  'ollama-search': 'ollama',
  'minimax-code': 'minimax',
  'minimax-code-global': 'minimax',
  'opencode-zen': 'opencode',
  'deepseek-web': 'deepseek',
  'muse-web': 'muse',
  'gemini-web': 'gemini',
  'chatgpt-web': 'openai',
  chatgpt: 'openai',
  // Short provider aliases used in model ids (`cc/claude-...`, `gh/gpt-...`)
  cc: 'claude',
  cx: 'codex',
  gh: 'github',
  moonshot: 'kimi'
};

/** SVG-only marks shipped by the reference (no PNG twin). */
const SVG_ONLY = new Set(['codewhale', 'pi', 'smelt']);

const MODEL_FAMILY_ICONS: [string, string][] = [
  ['claude', 'claude'],
  ['gpt-', 'openai'],
  ['chatgpt', 'openai'],
  ['codex', 'codex'],
  ['o1', 'openai'],
  ['o3', 'openai'],
  ['o4-', 'openai'],
  ['gemini', 'gemini'],
  ['gemma', 'gemini'],
  ['grok', 'xai'],
  ['deepseek', 'deepseek'],
  ['qwen', 'qwen'],
  ['qwq', 'qwen'],
  ['glm', 'glm'],
  ['kimi', 'kimi'],
  ['moonshot', 'kimi'],
  ['mistral', 'mistral'],
  ['codestral', 'mistral'],
  ['devstral', 'mistral'],
  ['magistral', 'mistral'],
  ['minimax', 'minimax'],
  ['mimo', 'xiaomi-mimo'],
  ['command-', 'cohere'],
  ['nemotron', 'nvidia'],
  ['sonar', 'perplexity'],
  ['hermes', 'nous']
];

// Runtime only — first 404 remembers the id for the whole session.
const failedIds = new Set<string>();

function normalizeId(providerId: string | null | undefined): string {
  return typeof providerId === 'string' ? providerId.trim().toLowerCase() : '';
}

/** Resolve icon file id (after alias). Empty if previously failed this session. */
export function resolveProviderIconId(providerId: string | null | undefined): string {
  const id = normalizeId(providerId);
  if (!id || failedIds.has(id)) return '';
  let aliased: string;
  if (id.startsWith('openai-compatible-')) {
    aliased = id.startsWith('openai-compatible-responses-') ? 'oai-r' : 'oai-cc';
  } else if (id.startsWith('anthropic-compatible-')) {
    aliased = 'anthropic-m';
  } else if (id.startsWith('custom-embedding-')) {
    aliased = 'selfhosted-embedding';
  } else {
    aliased = ICON_ALIASES[id] ?? id;
  }
  if (failedIds.has(aliased)) return '';
  return aliased;
}

function srcFor(stem: string): string {
  return `/providers/${stem}.${SVG_ONLY.has(stem) ? 'svg' : 'png'}`;
}

/** `/providers/{id}.png` or null when previously failed. */
export function getProviderIconSrc(providerId: string | null | undefined): string | null {
  const id = resolveProviderIconId(providerId);
  return id ? srcFor(id) : null;
}

/** Model-family mark (Claude/GPT/Gemini/...) or the serving provider's mark. */
export function getModelIconSrc(
  providerId: string | null | undefined,
  modelId: string | null | undefined
): string | null {
  const raw = typeof modelId === 'string' ? modelId : '';
  const short = (raw.includes('/') ? raw.slice(raw.lastIndexOf('/') + 1) : raw).toLowerCase();
  if (short) {
    for (const [needle, stem] of MODEL_FAMILY_ICONS) {
      const hit =
        short.startsWith(needle) ||
        short.includes(`-${needle}`) ||
        (needle.length > 3 && short.includes(needle));
      if (hit && !failedIds.has(stem)) return srcFor(stem);
    }
  }
  const prefix = raw.includes('/') ? raw.slice(0, raw.indexOf('/')) : '';
  return getProviderIconSrc(providerId) ?? (prefix ? getProviderIconSrc(prefix) : null);
}

/** Call from img onerror so later mounts skip the request. */
export function markProviderIconMissing(src: string | null | undefined): void {
  const m = typeof src === 'string' ? src.match(/^\/providers\/([^/]+)\.(png|svg)$/i) : null;
  if (m) failedIds.add(m[1].toLowerCase());
}

/** Two-letter monogram used when no brand mark ships for a provider. */
export function providerMonogram(label: string | null | undefined): string {
  const clean = (label ?? '').replace(/[^a-zA-Z0-9 ]/g, ' ').trim();
  if (!clean) return '?';
  const words = clean.split(/\s+/);
  const letters = words.length > 1 ? words[0][0] + words[1][0] : clean.slice(0, 2);
  return letters.toUpperCase();
}
