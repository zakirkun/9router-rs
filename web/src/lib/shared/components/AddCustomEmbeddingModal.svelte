<script>
  import { untrack } from "svelte";
  import { Modal, Input, Button, Badge } from "$lib/shared/components";

  const DEFAULT_BASE_URL = "https://api.openai.com/v1";

  // Dual-mode modal: edit when `node` provided, add otherwise
  let { isOpen, onClose, onCreated = undefined, onSaved = undefined, node = undefined } = $props();

  const isEdit = $derived(!!node);
  let formData = $state({
    name: "",
    prefix: "",
    baseUrl: DEFAULT_BASE_URL,
  });
  let submitting = $state(false);
  let checkKey = $state("");
  let checkModelId = $state("");
  let validating = $state(false);
  let validationResult = $state(null);

  $effect(() => {
    const open = isOpen;
    const edit = isEdit;
    const currentNode = node;
    untrack(() => {
      if (!open) return;
      validationResult = null;
      checkKey = "";
      checkModelId = "";
      if (edit) {
        formData = {
          name: currentNode.name || "",
          prefix: currentNode.prefix || "",
          baseUrl: currentNode.baseUrl || DEFAULT_BASE_URL,
        };
      } else {
        formData = { name: "", prefix: "", baseUrl: DEFAULT_BASE_URL };
      }
    });
  });

  const handleSubmit = async () => {
    if (!formData.name.trim() || !formData.prefix.trim() || !formData.baseUrl.trim()) return;
    submitting = true;
    try {
      const url = isEdit ? `/api/provider-nodes/${node.id}` : "/api/provider-nodes";
      const method = isEdit ? "PUT" : "POST";
      const payload = {
        name: formData.name,
        prefix: formData.prefix,
        baseUrl: formData.baseUrl,
      };
      if (!isEdit) payload.type = "custom-embedding";

      const res = await fetch(url, {
        method,
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = await res.json();
      if (res.ok) {
        if (isEdit) onSaved?.(data.node);
        else onCreated?.(data.node);
      }
    } catch (error) {
      console.log("Error saving custom embedding node:", error);
    } finally {
      submitting = false;
    }
  };

  const handleValidate = async () => {
    validating = true;
    try {
      const res = await fetch("/api/provider-nodes/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: formData.baseUrl,
          apiKey: checkKey,
          type: "custom-embedding",
          modelId: checkModelId.trim() || undefined,
        }),
      });
      const data = await res.json();
      validationResult = data;
    } catch {
      validationResult = { valid: false, error: "Network error" };
    } finally {
      validating = false;
    }
  };
</script>

<Modal {isOpen} title={isEdit ? "Edit Custom Embedding" : "Add Custom Embedding"} {onClose}>
  <div class="flex flex-col gap-4">
    <Input
      label="Name"
      value={formData.name}
      onChange={(e) => (formData = { ...formData, name: e.target.value })}
      placeholder="Voyage AI"
      hint="Required. A friendly label for this embedding provider."
    />
    <Input
      label="Prefix"
      value={formData.prefix}
      onChange={(e) => (formData = { ...formData, prefix: e.target.value })}
      placeholder="voyage"
      hint="Required. Used as the provider prefix for model IDs (e.g. voyage/voyage-3)."
    />
    <Input
      label="Base URL"
      value={formData.baseUrl}
      onChange={(e) => (formData = { ...formData, baseUrl: e.target.value })}
      placeholder="https://api.voyageai.com/v1"
      hint="Most embedding APIs are OpenAI-compatible: Voyage, Cohere, Jina, Mistral, Together..."
    />
    <Input
      label="API Key (for Check)"
      type="password"
      value={checkKey}
      onChange={(e) => (checkKey = e.target.value)}
    />
    <Input
      label="Model ID (for Check)"
      value={checkModelId}
      onChange={(e) => (checkModelId = e.target.value)}
      placeholder="e.g. voyage-3, embed-english-v3.0, text-embedding-3-small"
      hint="Required for validation. Will send a test embeddings request."
    />
    <div class="flex items-center gap-3">
      <Button
        onClick={handleValidate}
        disabled={!checkKey || !checkModelId.trim() || validating || !formData.baseUrl.trim()}
        variant="secondary"
      >
        {validating ? "Checking..." : "Check"}
      </Button>
      {#if validationResult}
        {#if validationResult.valid}
          <Badge variant="success">Valid</Badge>
          {#if validationResult.dimensions}
            <span class="text-sm text-text-muted">{validationResult.dimensions} dims</span>
          {/if}
        {:else}
          <div class="flex flex-col gap-1">
            <Badge variant="error">Invalid</Badge>
            {#if validationResult.error}
              <span class="text-sm text-red-500">{validationResult.error}</span>
            {/if}
          </div>
        {/if}
      {/if}
    </div>
    <div class="flex gap-2">
      <Button
        onClick={handleSubmit}
        fullWidth
        disabled={!formData.name.trim() || !formData.prefix.trim() || !formData.baseUrl.trim() || submitting}
      >
        {submitting ? (isEdit ? "Saving..." : "Creating...") : (isEdit ? "Save" : "Create")}
      </Button>
      <Button onClick={onClose} variant="ghost" fullWidth>Cancel</Button>
    </div>
  </div>
</Modal>
