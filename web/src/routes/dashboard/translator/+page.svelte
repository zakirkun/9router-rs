<script lang="ts">
  import { api } from '$lib/api';
  import { toasts } from '$lib/stores/toast.svelte';
  import Icon from '$lib/components/Icon.svelte';

  const PRESETS: Record<string, { label: string; body: Record<string, unknown> }> = {
    openai_to_claude: {
      label: 'OpenAI Chat → Claude',
      body: {
        model: 'anthropic/claude-sonnet-4-5',
        stream: true,
        max_tokens: 1024,
        messages: [
          { role: 'system', content: 'You are a concise Rust systems engineer.' },
          { role: 'user', content: 'Explain zero-copy streaming in Axum.' }
        ]
      }
    },
    claude_to_openai: {
      label: 'Claude Messages → OpenAI',
      body: {
        model: 'openai/gpt-4o',
        stream: true,
        max_tokens: 512,
        system: 'Respond in JSON.',
        messages: [{ role: 'user', content: [{ type: 'text', text: 'List 3 Rust crates.' }] }]
      }
    },
    openai_to_gemini: {
      label: 'OpenAI Chat → Gemini',
      body: {
        model: 'gemini/gemini-2.5-pro',
        stream: true,
        messages: [{ role: 'user', content: 'Summarize HTTP/2 multiplexing.' }]
      }
    }
  };

  let inputJson = $state(JSON.stringify(PRESETS.openai_to_claude.body, null, 2));
  let running = $state(false);
  let activeStep = $state<1 | 2 | 3>(3);
  let step1Result = $state<Record<string, unknown> | null>(null);
  let step2Result = $state<Record<string, unknown> | null>(null);
  let step3Result = $state<Record<string, unknown> | null>(null);
  let errorMsg = $state<string | null>(null);

  function loadPreset(key: string) {
    const preset = PRESETS[key];
    if (!preset) return;
    inputJson = JSON.stringify(preset.body, null, 2);
    step1Result = null;
    step2Result = null;
    step3Result = null;
    errorMsg = null;
  }

  async function inspectAll() {
    if (running) return;
    errorMsg = null;
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(inputJson) as Record<string, unknown>;
    } catch {
      errorMsg = 'Input must be valid JSON.';
      return;
    }

    running = true;
    try {
      const [r1, r2, r3] = await Promise.all([
        api.translateStep(1, parsed),
        api.translateStep(2, parsed),
        api.translateStep(3, parsed)
      ]);
      step1Result = r1;
      step2Result = r2;
      step3Result = r3;
      toasts.success('Translation pipeline inspected');
    } catch (e) {
      errorMsg = e instanceof Error ? e.message : 'Translation failed';
      toasts.error(errorMsg);
    } finally {
      running = false;
    }
  }

  let currentOutput = $derived(
    activeStep === 1 ? step1Result : activeStep === 2 ? step2Result : step3Result
  );
</script>

<div class="space-y-6">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div>
      <h1 class="text-xl font-semibold tracking-tight text-ink">Translator Inspector</h1>
      <p class="mt-0.5 text-sm text-muted">
        Inspect how 9Router detects source formats, pivots through OpenAI canonical form, and emits target wire payloads.
      </p>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      {#each Object.entries(PRESETS) as [key, p] (key)}
        <button
          type="button"
          onclick={() => loadPreset(key)}
          class="rounded-md border border-border bg-panel px-2.5 py-1.5 text-xs font-medium text-muted hover:border-border-strong hover:text-ink"
        >
          {p.label}
        </button>
      {/each}
    </div>
  </div>

  {#if errorMsg}
    <div class="flex items-center gap-2 rounded-md border border-danger/40 bg-danger/10 px-3.5 py-2.5 text-xs text-danger">
      <Icon name="alert" size={14} />
      <span>{errorMsg}</span>
    </div>
  {/if}

  <div class="grid gap-4 lg:grid-cols-2">
    <section class="flex flex-col overflow-hidden rounded-lg border border-border bg-panel">
      <div class="flex items-center justify-between border-b border-border px-4 py-3">
        <h2 class="text-sm font-semibold text-ink">Client Request Payload</h2>
        <button
          type="button"
          onclick={inspectAll}
          disabled={running}
          class="inline-flex items-center gap-1.5 rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-white hover:bg-accent-hover disabled:opacity-50"
        >
          <Icon name="search" size={13} />
          <span>{running ? 'Translating…' : 'Run Pipeline'}</span>
        </button>
      </div>
      <textarea
        bind:value={inputJson}
        rows={18}
        spellcheck="false"
        aria-label="Client JSON payload"
        class="w-full flex-1 resize-y bg-canvas p-4 font-mono text-xs leading-relaxed text-ink focus:outline-none"
      ></textarea>
    </section>

    <section class="flex flex-col overflow-hidden rounded-lg border border-border bg-panel">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-border px-4 py-2.5">
        <div class="flex items-center gap-1">
          {#each [1, 2, 3] as step (step)}
            <button
              type="button"
              onclick={() => (activeStep = step as 1 | 2 | 3)}
              class="rounded-md px-2.5 py-1 text-xs font-medium transition-colors"
              class:bg-elevated={activeStep === step}
              class:text-ink={activeStep === step}
              class:text-muted={activeStep !== step}
            >
              {step === 1 ? '1. Detect' : step === 2 ? '2. OpenAI Pivot' : '3. Target Wire'}
            </button>
          {/each}
        </div>
        {#if step1Result}
          <span class="font-mono text-[11px] text-subtle">
            {step1Result.sourceFormat} → {step1Result.targetFormat}
          </span>
        {/if}
      </div>

      <div class="flex-1 overflow-auto bg-canvas p-4">
        {#if currentOutput}
          <pre class="font-mono text-xs leading-relaxed whitespace-pre-wrap text-ink">{JSON.stringify(currentOutput, null, 2)}</pre>
        {:else}
          <div class="flex h-64 items-center justify-center text-xs text-subtle">
            Click "Run Pipeline" to inspect all 3 translation stages.
          </div>
        {/if}
      </div>
    </section>
  </div>
</div>
