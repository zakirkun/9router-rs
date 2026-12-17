<script>
  import { untrack } from "svelte";
  import { Button, Modal, Select, Toggle } from "$lib/shared/components";
  import { CAPACITY_META, STT_TRANSPORT_META, STT_TRANSPORTS } from "$lib/shared/constants/models";

  const defaultCaps = () => Object.fromEntries(Object.keys(CAPACITY_META).map((key) => [key, false]));

  let { isOpen = false, providerAlias, providerDisplayAlias = "", onSave, onClose } = $props();

  let modelId = $state("");
  let caps = $state(defaultCaps());
  let modelType = $state("llm");
  let testStatus = $state(null);
  let testError = $state("");
  let saving = $state(false);
  let transport = $state("");

  $effect(() => {
    if (isOpen) {
      untrack(() => {
        modelId = "";
        caps = defaultCaps();
        modelType = "llm";
        transport = "";
        testStatus = null;
        testError = "";
      });
    }
  });

  function autofocus(node) {
    node.focus();
  }

  function stripAlias(id) {
    const prefix = `${providerAlias}/`;
    return id.startsWith(prefix) ? id.slice(prefix.length) : id;
  }

  async function handleTest() {
    const cleanId = stripAlias(modelId.trim());
    if (!cleanId) return;
    testStatus = "testing";
    testError = "";
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerAlias}/${cleanId}`, kind: modelType }),
      });
      const data = await res.json();
      testStatus = data.ok ? "ok" : "error";
      testError = data.error || "";
    } catch (err) {
      testStatus = "error";
      testError = err.message;
    }
  }

  async function handleSave() {
    const cleanId = stripAlias(modelId.trim());
    if (!cleanId || saving) return;
    saving = true;
    try {
      await onSave?.(cleanId, modelType, modelType === "llm" ? caps : undefined, modelType === "stt" ? transport : null);
    } finally {
      saving = false;
    }
  }

  function handleKeyDown(e) {
    if (e.key === "Enter") handleTest();
  }
</script>

<Modal {isOpen} {onClose} title="Add Custom Model">
  <div class="flex flex-col gap-4">
    <Select
      label="Model type"
      value={modelType}
      options={[
        { value: "llm", label: "Chat / LLM" },
        { value: "stt", label: "Speech to text (STT)" },
      ]}
      onChange={(e) => {
        modelType = e.target.value;
        caps = defaultCaps();
        transport = "";
        testStatus = null;
        testError = "";
      }}
      disabled={saving || testStatus === "testing"}
      hint={modelType === "llm"
        ? "Chat models appear in this provider's Available Models."
        : "Audio transcription models use /v1/audio/transcriptions."}
    />
    <div>
      <label class="text-sm font-medium mb-1.5 block">Model ID</label>
      <div class="flex gap-2">
        <input
          type="text"
          use:autofocus
          value={modelId}
          oninput={(e) => {
            modelId = e.currentTarget.value;
            testStatus = null;
            testError = "";
          }}
          onkeydown={handleKeyDown}
          placeholder="e.g. claude-opus-4-5"
          class="flex-1 px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary"
        />
        <Button
          variant="secondary"
          icon="science"
          loading={testStatus === "testing"}
          onClick={handleTest}
          disabled={!modelId.trim() || testStatus === "testing"}
        >
          {testStatus === "testing" ? "Testing..." : "Test"}
        </Button>
      </div>
      <p class="text-xs text-text-muted mt-1">
        Sent to provider as: <code class="font-mono bg-sidebar px-1 rounded">{stripAlias(modelId.trim()) || "model-id"}</code>
      </p>
    </div>

    {#if modelType === "llm"}
      <div>
        <label class="text-sm font-medium mb-1.5 block">Capabilities</label>
        <div class="flex flex-wrap gap-4">
          {#each Object.entries(CAPACITY_META) as [key, meta] (key)}
            <Toggle
              checked={!!caps[key]}
              onChange={(v) => (caps = { ...caps, [key]: v })}
              label={meta.label}
              description={meta.desc}
              size="sm"
            />
          {/each}
        </div>
      </div>
    {/if}

    {#if modelType === "stt"}
      <Select
        label="Transport"
        value={transport}
        onChange={(e) => (transport = e.target.value)}
        placeholder="Provider default (REST)"
        options={STT_TRANSPORTS.map((t) => ({ value: t, label: STT_TRANSPORT_META[t].label }))}
        hint="Realtime transport marker for the STT dispatcher. Empty keeps the provider's REST format."
      />
    {/if}

    {#if testStatus === "ok"}
      <div class="flex items-center gap-2 text-sm text-green-600">
        <span class="material-symbols-outlined text-base">check_circle</span>
        Model is reachable
      </div>
    {/if}
    {#if testStatus === "error"}
      <div class="flex items-start gap-2 text-sm text-red-500">
        <span class="material-symbols-outlined text-base shrink-0">cancel</span>
        <span>{testError || "Model not reachable"}</span>
      </div>
    {/if}

    <div class="flex gap-2 pt-1">
      <Button onClick={onClose} variant="ghost" fullWidth size="sm">Cancel</Button>
      <Button onClick={handleSave} fullWidth size="sm" disabled={!modelId.trim() || saving}>
        {saving ? "Adding..." : "Add Model"}
      </Button>
    </div>
  </div>
</Modal>
