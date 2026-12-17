<script>
  import { Card, Button } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { useTheme } from "$lib/shared/hooks/useTheme.svelte.js";
  import MonacoEditor from "./MonacoEditor.svelte";

  const STEPS = [
    { id: 1, label: "Client Request", file: "1_req_client.json", lang: "json", desc: "Raw request from client" },
    { id: 2, label: "Source Body", file: "2_req_source.json", lang: "json", desc: "After initial conversion" },
    { id: 3, label: "OpenAI Intermediate", file: "3_req_openai.json", lang: "json", desc: "source → openai" },
    { id: 4, label: "Target Request", file: "4_req_target.json", lang: "json", desc: "openai → target + URL + headers" },
    { id: 5, label: "Provider Response", file: "5_res_provider.txt", lang: "text", desc: "Raw SSE from provider" },
    { id: 6, label: "OpenAI Response", file: "6_res_openai.txt", lang: "text", desc: "target → openai (response)" },
    { id: 7, label: "Client Response", file: "7_res_client.txt", lang: "text", desc: "Final response to client" },
  ];

  const EDITOR_OPTIONS = {
    minimap: { enabled: false },
    fontSize: 12,
    lineNumbers: "on",
    scrollBeyondLastLine: false,
    wordWrap: "on",
    automaticLayout: true,
  };

  const BADGE_COLORS = {
    blue: "bg-blue-500/10 text-blue-500",
    orange: "bg-orange-500/10 text-orange-500",
    green: "bg-green-500/10 text-green-600 dark:text-green-400",
    purple: "bg-purple-500/10 text-purple-500",
  };

  const theme = useTheme();
  const clip = useCopyToClipboard();

  let contents = $state({});
  let expanded = $state({ 1: true });
  let loading = $state({});
  let meta = $state(null);

  function setLoad(key, val) {
    loading = { ...loading, [key]: val };
  }
  function setContent(id, val) {
    contents = { ...contents, [id]: val };
  }
  function toggle(id) {
    expanded = { ...expanded, [id]: !expanded[id] };
  }

  function openNext(nextId) {
    const next = {};
    STEPS.forEach((s) => {
      next[s.id] = false;
    });
    next[nextId] = true;
    expanded = next;
  }

  async function handleLoad(stepId) {
    const step = STEPS.find((s) => s.id === stepId);
    setLoad(`load-${stepId}`, true);
    try {
      const res = await fetch(`/api/translator/load?file=${step.file}`);
      const data = await res.json();
      if (data.success) {
        setContent(stepId, data.content);
        if (stepId === 1) await detectMeta(data.content);
      } else {
        alert(data.error || "File not found");
      }
    } catch (e) {
      alert(e.message);
    }
    setLoad(`load-${stepId}`, false);
  }

  async function detectMeta(rawContent) {
    try {
      const body = typeof rawContent === "string" ? JSON.parse(rawContent) : rawContent;
      const res = await fetch("/api/translator/translate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ step: 1, body }),
      });
      const data = await res.json();
      if (data.success) meta = data.result;
    } catch {
      /* ignore */
    }
  }

  function save(file, content) {
    return fetch("/api/translator/save", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ file, content }),
    }).catch(() => {});
  }

  async function handleToOpenAI() {
    setLoad("toOpenAI", true);
    try {
      const raw = contents[1];
      const body = JSON.parse(raw);
      save("1_req_client.json", raw);
      save(
        "2_req_source.json",
        JSON.stringify({ timestamp: new Date().toISOString(), headers: {}, body: body.body || body }, null, 2)
      );

      const res = await fetch("/api/translator/translate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ step: 2, body }),
      });
      const data = await res.json();
      if (!data.success) {
        alert(data.error);
        return;
      }
      const str = JSON.stringify(data.result.body, null, 2);
      setContent(3, str);
      openNext(3);
    } catch (e) {
      alert(e.message);
    } finally {
      setLoad("toOpenAI", false);
    }
  }

  async function handleToTarget() {
    setLoad("toTarget", true);
    try {
      const raw = contents[3];
      const openaiBody = JSON.parse(raw);
      save("3_req_openai.json", raw);

      const res = await fetch("/api/translator/translate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ step: 3, body: { ...openaiBody, provider: meta?.provider, model: meta?.model } }),
      });
      const data = await res.json();
      if (!data.success) {
        alert(data.error);
        return;
      }
      const step4Content = { ...data.result, provider: meta?.provider, model: meta?.model };
      setContent(4, JSON.stringify(step4Content, null, 2));
      openNext(4);
    } catch (e) {
      alert(e.message);
    } finally {
      setLoad("toTarget", false);
    }
  }

  async function handleSend() {
    setLoad("send", true);
    try {
      const raw = contents[4];
      const step4 = JSON.parse(raw);
      save("4_req_target.json", raw);

      const provider = step4.provider || meta?.provider;
      const model = step4.model || meta?.model;

      if (!provider || !model) {
        alert("Missing provider or model. Please run step 1 first to detect them.");
        return;
      }

      const res = await fetch("/api/translator/send", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider, model, body: step4.body || step4 }),
      });

      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: res.statusText }));
        alert(err.error || "Send failed");
        return;
      }

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let full = "";
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        full += decoder.decode(value, { stream: true });
      }

      setContent(5, full);
      openNext(5);

      await fetch("/api/translator/save", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ file: "5_res_provider.txt", content: full }),
      });
    } catch (e) {
      alert(e.message);
    } finally {
      setLoad("send", false);
    }
  }

  async function handleCopy(id) {
    if (!contents[id]) return;
    clip.copy(contents[id], `translator-step-${id}`);
  }

  function handleFormat(id) {
    try {
      const obj = JSON.parse(contents[id]);
      setContent(id, JSON.stringify(obj, null, 2));
    } catch {
      /* not JSON, skip */
    }
  }
</script>

{#snippet metaBadge(label, value, color)}
  <span class={`inline-flex items-center gap-1 px-2 py-0.5 rounded text-xs font-mono ${BADGE_COLORS[color]}`}>
    <span class="text-text-muted/70 font-sans text-[10px]">{label}:</span>{value}
  </span>
{/snippet}

{#snippet stepAction(stepId)}
  {#if stepId === 1}
    <Button size="sm" icon="arrow_forward" loading={loading["toOpenAI"]} onClick={handleToOpenAI}>→ OpenAI</Button>
  {:else if stepId === 3}
    <Button size="sm" icon="arrow_forward" loading={loading["toTarget"]} onClick={handleToTarget}>→ Target</Button>
  {:else if stepId === 4}
    <Button size="sm" icon="send" loading={loading["send"]} onClick={handleSend}>Send</Button>
  {/if}
{/snippet}

<div class="p-8 space-y-3">
  <!-- Header -->
  <div class="flex items-center justify-between mb-2">
    <div>
      <h1 class="text-2xl font-bold text-text-main">Translator Debug</h1>
      <p class="text-sm text-text-muted mt-1">Replay request flow — matches log files</p>
    </div>
    {#if meta}
      <div class="flex items-center gap-2 flex-wrap justify-end">
        {@render metaBadge("src", meta.sourceFormat, "blue")}
        <span class="material-symbols-outlined text-text-muted text-[14px]">arrow_forward</span>
        {@render metaBadge("dst", meta.targetFormat, "orange")}
        {@render metaBadge("provider", meta.provider, "green")}
        {@render metaBadge("model", meta.model, "purple")}
      </div>
    {/if}
  </div>

  {#each STEPS as step (step.id)}
    {@const isExpanded = !!expanded[step.id]}
    {@const content = contents[step.id] || ""}
    <Card>
      <div class="p-4 space-y-3">
        <!-- Step header -->
        <div class="flex items-center justify-between">
          <button
            type="button"
            aria-expanded={isExpanded}
            onclick={() => toggle(step.id)}
            class="flex items-center gap-2 flex-1 text-left group"
          >
            <span class="material-symbols-outlined text-[20px] text-text-muted group-hover:text-primary transition-colors">
              {isExpanded ? "expand_more" : "chevron_right"}
            </span>
            <span class="text-xs font-mono text-text-muted w-4">{step.id}</span>
            <h3 class="text-sm font-semibold text-text-main">{step.label}</h3>
            <span class="text-xs text-text-muted font-mono">{step.file}</span>
            {#if content}
              <span class="text-xs text-green-600 dark:text-green-400">({content.length} chars)</span>
            {/if}
          </button>
          {#if !isExpanded}
            <div class="flex gap-1 shrink-0">
              <Button
                size="sm"
                variant="ghost"
                icon="folder_open"
                aria-label={`Load ${step.label}`}
                loading={loading[`load-${step.id}`]}
                onClick={() => handleLoad(step.id)}
              />
              {@render stepAction(step.id)}
            </div>
          {/if}
        </div>

        <!-- Expanded content -->
        {#if isExpanded}
          <div class="border border-border rounded-lg overflow-hidden">
            <MonacoEditor
              height="400px"
              defaultLanguage={step.lang === "text" ? "plaintext" : "json"}
              value={content}
              onChange={(v) => {
                setContent(step.id, v || "");
                if (step.id === 1) detectMeta(v || "");
              }}
              theme={theme.isDark ? "vs-dark" : "vs"}
              options={EDITOR_OPTIONS}
            />
          </div>
          <div class="flex gap-2 flex-wrap">
            <Button size="sm" variant="outline" icon="folder_open" loading={loading[`load-${step.id}`]} onClick={() => handleLoad(step.id)}>Load</Button>
            <Button size="sm" variant="outline" icon="data_object" onClick={() => handleFormat(step.id)}>Format</Button>
            <Button size="sm" variant="outline" icon="content_copy" onClick={() => handleCopy(step.id)}>Copy</Button>
            {@render stepAction(step.id)}
          </div>
        {/if}
      </div>
    </Card>
  {/each}
</div>
