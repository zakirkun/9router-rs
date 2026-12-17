<script lang="ts">
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from './Icon.svelte';

  let {
    modelId,
    origin = 'http://localhost:20128'
  }: {
    modelId: string;
    origin?: string;
  } = $props();

  let tab = $state<'curl' | 'openai' | 'anthropic'>('curl');
  let copied = $state(false);

  let snippet = $derived.by(() => {
    const cleanOrigin = origin.replace(/\/+$/, '');
    if (tab === 'openai') {
      return `from openai import OpenAI

client = OpenAI(
    base_url="${cleanOrigin}/v1",
    api_key="sk-9router-local",
)

resp = client.chat.completions.create(
    model="${modelId}",
    messages=[{"role": "user", "content": "Hello from 9Router"}],
    stream=True,
)
for chunk in resp:
    print(chunk.choices[0].delta.content or "", end="")`;
    }
    if (tab === 'anthropic') {
      return `import anthropic

client = anthropic.Anthropic(
    base_url="${cleanOrigin}",
    api_key="sk-9router-local",
)

msg = client.messages.create(
    model="${modelId}",
    max_tokens=512,
    messages=[{"role": "user", "content": "Hello from 9Router"}],
)
print(msg.content[0].text)`;
    }
    return `curl ${cleanOrigin}/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -H "Authorization: Bearer sk-9router-local" \\
  -d '{
    "model": "${modelId}",
    "stream": false,
    "messages": [
      {"role": "user", "content": "Hello from 9Router"}
    ]
  }'`;
  });

  async function copySnippet() {
    await navigator.clipboard.writeText(snippet);
    copied = true;
    toasts.success(`Copied ${tab.toUpperCase()} snippet`);
    setTimeout(() => (copied = false), 1500);
  }
</script>

<div class="overflow-hidden rounded-lg border border-border bg-panel-subtle">
  <div class="flex items-center justify-between border-b border-border bg-rail px-2.5 py-1.5">
    <div class="flex items-center gap-1" role="tablist" aria-label="Snippet protocol">
      {#each [
        { id: 'curl', label: 'cURL' },
        { id: 'openai', label: 'OpenAI Python' },
        { id: 'anthropic', label: 'Anthropic SDK' }
      ] as t}
        <button
          type="button"
          role="tab"
          aria-selected={tab === t.id}
          class="rounded-md px-2.5 py-1 text-xs font-medium transition-colors"
          class:bg-panel={tab === t.id}
          class:text-ink={tab === t.id}
          class:border={tab === t.id}
          class:border-border={tab === t.id}
          class:text-subtle={tab !== t.id}
          class:hover:text-ink={tab !== t.id}
          onclick={() => (tab = t.id as 'curl' | 'openai' | 'anthropic')}
        >
          {t.label}
        </button>
      {/each}
    </div>
    <button
      type="button"
      class="btn btn-ghost btn-sm h-7 px-2 text-xs"
      onclick={copySnippet}
    >
      <Icon name={copied ? 'check' : 'copy'} size={13} />
      <span>{copied ? 'Copied' : 'Copy'}</span>
    </button>
  </div>
  <pre
    class="overflow-x-auto p-3 font-mono text-[12px] leading-relaxed text-ink"
  ><code>{snippet}</code></pre>
</div>
