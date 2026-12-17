<script>
  import { untrack } from "svelte";
  import { Button, Badge, Input, Modal, Select } from "$lib/shared/components";

  const apiTypeOptions = [
    { value: "chat", label: "Chat Completions" },
    { value: "responses", label: "Responses API" },
  ];

  let { isOpen = false, node = null, onSave, onClose, isAnthropic = false } = $props();

  let formData = $state({
    name: "",
    prefix: "",
    apiType: "chat",
    baseUrl: "https://api.openai.com/v1",
  });
  let saving = $state(false);
  let checkKey = $state("");
  let checkModelId = $state("");
  let validating = $state(false);
  let validationResult = $state(null);

  $effect(() => {
    const n = node;
    const anth = isAnthropic;
    if (n) {
      untrack(() => {
        formData = {
          name: n.name || "",
          prefix: n.prefix || "",
          apiType: n.apiType || "chat",
          baseUrl: n.baseUrl || (anth ? "https://api.anthropic.com/v1" : "https://api.openai.com/v1"),
        };
      });
    }
  });

  async function handleSubmit() {
    if (!formData.name.trim() || !formData.prefix.trim() || !formData.baseUrl.trim()) return;
    saving = true;
    try {
      const payload = {
        name: formData.name,
        prefix: formData.prefix,
        baseUrl: formData.baseUrl,
      };
      if (!isAnthropic) {
        payload.apiType = formData.apiType;
      }
      await onSave?.(payload);
    } finally {
      saving = false;
    }
  }

  async function handleValidate() {
    validating = true;
    try {
      const res = await fetch("/api/provider-nodes/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          baseUrl: formData.baseUrl,
          apiKey: checkKey,
          type: isAnthropic ? "anthropic-compatible" : "openai-compatible",
          modelId: checkModelId.trim() || undefined,
        }),
      });
      const data = await res.json();
      validationResult = data.valid ? "success" : "failed";
    } catch {
      validationResult = "failed";
    } finally {
      validating = false;
    }
  }
</script>

{#if node}
  <Modal {isOpen} title={`Edit ${isAnthropic ? "Anthropic" : "OpenAI"} Compatible`} {onClose}>
    <div class="flex flex-col gap-4">
      <Input
        label="Name"
        value={formData.name}
        onChange={(e) => (formData = { ...formData, name: e.target.value })}
        placeholder={`${isAnthropic ? "Anthropic" : "OpenAI"} Compatible (Prod)`}
        hint="Required. A friendly label for this node."
      />
      <Input
        label="Prefix"
        value={formData.prefix}
        onChange={(e) => (formData = { ...formData, prefix: e.target.value })}
        placeholder={isAnthropic ? "ac-prod" : "oc-prod"}
        hint="Required. Used as the provider prefix for model IDs."
      />
      {#if !isAnthropic}
        <Select
          label="API Type"
          options={apiTypeOptions}
          value={formData.apiType}
          onChange={(e) => (formData = { ...formData, apiType: e.target.value })}
        />
      {/if}
      <Input
        label="Base URL"
        value={formData.baseUrl}
        onChange={(e) => (formData = { ...formData, baseUrl: e.target.value })}
        placeholder={isAnthropic ? "https://api.anthropic.com/v1" : "https://api.openai.com/v1"}
        hint={`Use the base URL (ending in /v1) for your ${isAnthropic ? "Anthropic" : "OpenAI"}-compatible API.`}
      />
      <div class="flex gap-2">
        <Input
          label="API Key (for Check)"
          type="password"
          value={checkKey}
          onChange={(e) => (checkKey = e.target.value)}
          class="flex-1"
        />
        <div class="pt-6">
          <Button onClick={handleValidate} disabled={!checkKey || validating || !formData.baseUrl.trim()} variant="secondary">
            {validating ? "Checking..." : "Check"}
          </Button>
        </div>
      </div>
      <Input
        label="Model ID (optional)"
        value={checkModelId}
        onChange={(e) => (checkModelId = e.target.value)}
        placeholder="e.g. my-model-id"
        hint="If provider lacks /models endpoint, enter a model ID to validate via chat/completions instead."
      />
      {#if validationResult}
        <Badge variant={validationResult === "success" ? "success" : "error"}>
          {validationResult === "success" ? "Valid" : "Invalid"}
        </Badge>
      {/if}
      <div class="flex gap-2">
        <Button onClick={handleSubmit} fullWidth disabled={!formData.name.trim() || !formData.prefix.trim() || !formData.baseUrl.trim() || saving}>
          {saving ? "Saving..." : "Save"}
        </Button>
        <Button onClick={onClose} variant="ghost" fullWidth>
          Cancel
        </Button>
      </div>
    </div>
  </Modal>
{/if}
