export interface BuiltinProviderOption {
  id: string;
  label: string;
  noKey?: boolean;
  placeholder?: string;
}

export const BUILTIN_PROVIDERS: BuiltinProviderOption[] = [
  { id: 'openai', label: 'OpenAI', placeholder: 'sk-...' },
  { id: 'anthropic', label: 'Anthropic (Claude)', placeholder: 'sk-ant-...' },
  { id: 'gemini', label: 'Google Gemini', placeholder: 'AIza...' },
  { id: 'openrouter', label: 'OpenRouter', placeholder: 'sk-or-...' },
  { id: 'deepseek', label: 'DeepSeek', placeholder: 'sk-...' },
  { id: 'groq', label: 'Groq', placeholder: 'gsk_...' },
  { id: 'xai', label: 'xAI (Grok)', placeholder: 'xai-...' },
  { id: 'mistral', label: 'Mistral AI', placeholder: '...' },
  { id: 'together', label: 'Together AI', placeholder: '...' },
  { id: 'fireworks', label: 'Fireworks AI', placeholder: 'fw_...' },
  { id: 'cerebras', label: 'Cerebras', placeholder: 'csk-...' },
  { id: 'perplexity', label: 'Perplexity', placeholder: 'pplx-...' },
  { id: 'cohere', label: 'Cohere', placeholder: '...' },
  { id: 'moonshot', label: 'Moonshot (Kimi)', placeholder: 'sk-...' },
  { id: 'qwen', label: 'Alibaba Qwen', placeholder: 'sk-...' },
  { id: 'glm', label: 'Zhipu GLM', placeholder: '...' },
  { id: 'minimax', label: 'MiniMax', placeholder: '...' },
  { id: 'nvidia', label: 'NVIDIA NIM', placeholder: 'nvapi-...' },
  { id: 'github', label: 'GitHub Models', placeholder: 'ghp_...' },
  { id: 'ollama-local', label: 'Ollama (Local)', noKey: true, placeholder: 'Optional' }
];
