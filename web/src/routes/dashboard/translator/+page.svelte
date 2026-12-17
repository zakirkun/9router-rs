<script lang="ts">
  import { api } from '$lib/api';
  import Icon from '$lib/components/Icon.svelte';
  import { toasts } from '$lib/stores/toast.svelte';

  const PRESETS: Record<string, { label: string; payload: Record<string, unknown> }> = {
    claude: {
      label: 'Claude Messages → OpenAI',
      payload: {
        model: 'openai/gpt-4o',
        max_tokens: 256,
        stream: true,
        system: 'Be concise.',
        messages: [{ role: 'user', content: 'Explain zero-copy streaming in Rust.' }]
      }
    },
    openai: {
      label: 'OpenAI Chat → Anthropic',
      payload: {
        model: 'claude/claude-sonnet-4-5-20250929',
        stream: true,
        messages: [
          { role: 'system', content: 'Respond in JSON.' },
          { role: 'user', content: 'List three systems languages.' }
        ]
      }
    },
    responses: {
      label: 'OpenAI Responses → Gemini',
      payload: {
        model: 'gemini/gemini-2.5-pro',
        input: 'Summarize HTTP/2 multiplexing in two sentences.',
        stream: false
      }
    },
    gemini: {
      label: 'Gemini Native → OpenAI',
      payload: {
        model: 'openai/gpt-4o-mini',
        contents: [{ role: 'user', parts: [{ text: 'Hello from Gemini format.' }] }]
      }
    }
  };

  let step = $state<1 | 2 | 3>(3);
  let inputJson = $state(JSON.stringify(PRESETS.claude.payload, null, 2));
  let result = $state<Record<string, unknown> | null>(null);
  let error = $state('');
  let running = $state(false);

  function loadPreset(key: string) {
    const preset = PRESETS[key];
    if (!preset) return;
    inputJson = JSON.stringify(preset.payload, null, 2);
    error = '';
  }

  function formatInput() {
    try {
      const parsed = JSON.parse(inputJson);
      inputJson = JSON.stringify(parsed, null, 2);
      error = '';
    } catch (err) {
      error = err instanceof Error ? err.message : 'Invalid JSON';
    }
  }

  async function runTranslate() {
    error = '';
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(inputJson) as Record<string, unknown>;
    } catch (err) {
      error = `Invalid JSON input: ${err instanceof Error ? err.message : 'parse error'}`;
      return;
    }

    running = true;
    try {
      result = await api.translateStep(step, parsed);
    } catch (err) {
      error = err instanceof Error ? err.message : 'Translation failed';
      result = null;
    } finally {
      running = false;
    }
  }

  async function copyResult() {
    if (!result) return;
    await navigator.clipboard.writeText(JSON.stringify(result, null, 2));
    toasts.success('Copied translated output');
  }
</script>

<svelte:head>
  <title>Translator Inspector · 9Router</title>
</svelte:head>

<div class="space-y-5">
  <div class="flex flex-wrap items-end justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Live Protocol Translator</h1>
      <p class="mt-0.5 text-sm text-ink-secondary">
        Inspect every hop of the Rust wire translation pipeline without sending upstream traffic.
      </p>
    </div>

    <div class="flex flex-wrap items-center gap-1.5">
      {#each Object.entries(PRESETS) as [key, p]}
        <button type="button" class="btn btn-secondary btn-sm" onclick={() => loadPreset(key)}>
          {p.label}
        </button>
      {/each}
    </div>
  </div>

  <!-- 3-step pipeline selector -->
  <section class="sheet grid divide-y divide-border sm:grid-cols-3 sm:divide-x sm:divide-y-0">
    {#each [
      { id: 1, title: 'Step 1 · Client → OpenAI', desc: 'Normalize incoming protocol into canonical OpenAI IR' },
      { id: 2, title: 'Step 2 · OpenAI → Target', desc: 'Translate canonical IR into target provider body' },
      { id: 3, title: 'Step 3 · Full Target + URL', desc: 'Include resolved upstream URL & redacted headers' }
    ] as s}
      <button
        type="button"
        class="px-4 py-3 text-left transition-colors"
        class:bg-accent-soft={step === s.id}
        class:hover:bg-panel-subtle={step !== s.id}
        onclick={() => (step = s.id as 1 | 2 | 3)}
      >
        <div
          class="text-xs font-semibold"
          class:text-accent={step === s.id}
          class:text-ink={step !== s.id}
        >
          {s.title}
        </div>
        <div class="mt-0.5 text-[11px] text-subtle">{s.desc}</div>
      </button>
    {/each}
  </section>

  <!-- Split Workbench -->
  <div class="grid gap-5 lg:grid-cols-2">
    <section class="sheet flex flex-col overflow-hidden">
      <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-2.5">
        <span class="text-xs font-semibold text-ink">Client Request Payload (JSON)</span>
        <div class="flex items-center gap-2">
          <button type="button" class="btn btn-ghost btn-sm h-7 text-xs" onclick={formatInput}>
            Format
          </button>
          <button
            type="button"
            data-action="run-translate"
            class="btn btn-primary btn-sm h-7"
            disabled={running}
            onclick={runTranslate}
          >
            <Icon name="zap" size={12} />
            <span>{running ? 'Translating…' : 'Translate'}</span>
          </button>
        </div>
      </div>

      <textarea
        bind:value={inputJson}
        rows="18"
        spellcheck="false"
        class="flex-1 resize-y bg-panel p-4 font-mono text-xs leading-relaxed text-ink focus:outline-none"
      ></textarea>
    </section>

    <section class="sheet flex flex-col overflow-hidden">
      <div class="flex items-center justify-between border-b border-border bg-rail/60 px-4 py-2.5">
        <span class="text-xs font-semibold text-ink">Translated Output</span>
        {#if result}
          <button type="button" class="btn btn-secondary btn-sm h-7" onclick={copyResult}>
            <Icon name="copy" size={12} />
            <span>Copy JSON</span>
          </button>
        {/if}
      </div>

      {#if error}
        <div class="p-4">
          <div class="rounded-lg border border-danger/35 bg-danger-soft px-3.5 py-2.5 text-xs text-danger">
            {error}
          </div>
        </div>
      {:else if !result}
        <div class="flex flex-1 flex-col items-center justify-center p-8 text-center">
          <Icon name="code" size={24} class="text-subtle" />
          <p class="mt-2 text-sm font-medium text-ink-secondary">Ready to inspect</p>
          <p class="mt-1 max-w-xs text-xs text-subtle">
            Pick a preset or paste any OpenAI, Claude, Responses, or Gemini payload and click
            <strong class="text-ink">Translate</strong>.
          </p>
        </div>
      {:else}
        <div class="flex flex-wrap items-center gap-2 border-b border-border bg-panel-subtle/60 px-4 py-2 text-xs">
          {#if result.sourceFormat}
            <span class="pill pill-neutral font-mono">src: {result.sourceFormat}</span>
          {/if}
          {#if result.targetFormat}
            <span class="pill pill-accent font-mono">dst: {result.targetFormat}</span>
          {/if}
          {#if result.provider}
            <span class="pill pill-operational font-mono">{result.provider}</span>
          {/if}
          {#if result.url}
            <code class="truncate font-mono text-[11px] text-subtle">{result.url}</code>
          {/if}
        </div>
        <pre
          class="max-h-[460px] flex-1 overflow-auto p-4 font-mono text-xs leading-relaxed text-ink"
        ><code>{JSON.stringify(result, null, 2)}</code></pre>
      {/if}
    </section>
  </div>
</div>
