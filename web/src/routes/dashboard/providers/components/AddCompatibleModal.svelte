<script>
  import { untrack } from "svelte";
  import { Badge, Button, Input, Modal, Select } from "$lib/shared/components";

  const VARIANT_CONFIG = {
    openai: {
      title: "Add OpenAI Compatible",
      type: "openai-compatible",
      defaultBaseUrl: "https://api.openai.com/v1",
      namePlaceholder: "OpenAI Compatible (Prod)",
      prefixPlaceholder: "oc-prod",
      baseUrlHint: "Use the base URL (ending in /v1) for your OpenAI-compatible API.",
      modelIdPlaceholder: "e.g. gpt-4, claude-3-opus",
      errorLabel: "OpenAI Compatible",
      hasApiType: true,
    },
    anthropic: {
      title: "Add Anthropic Compatible",
      type: "anthropic-compatible",
      defaultBaseUrl: "https://api.anthropic.com/v1",
      namePlaceholder: "Anthropic Compatible (Prod)",
      prefixPlaceholder: "ac-prod",
      baseUrlHint: "Use the base URL (ending in /v1) for your Anthropic-compatible API. The system will append /messages.",
      modelIdPlaceholder: "e.g. claude-3-opus",
      errorLabel: "Anthropic Compatible",
      hasApiType: false,
    },
  };

  const API_TYPE_OPTIONS = [
    { value: "chat", label: "Chat Completions" },
    { value: "responses", label: "Responses API" },
  ];

  let { variant, isOpen, onClose, onCreated } = $props();

  const config = $derived(VARIANT_CONFIG[variant]);
  const initialFormData = (cfg = config) => ({
    name: "",
    prefix: "",
    ...(cfg.hasApiType ? { apiType: "chat" } : {}),
    baseUrl: cfg.defaultBaseUrl,
  });

  let formData = $state(initialFormData(VARIANT_CONFIG[untrack(() => variant)]));
  let submitting = $state(false);
  let checkKey = $state("");
  let checkModelId = $state("");
  let validating = $state(false);
  let validationResult = $state(null);

  const currentApiType = $derived(formData.apiType);

  // openai: reset baseUrl when apiType changes; anthropic: reset checks when opened
  $effect(() => {
    const cfg = config;
    if (cfg.hasApiType) {
      const _apiType = currentApiType;
      void _apiType;
      untrack(() => {
        formData = { ...formData, baseUrl: cfg.defaultBaseUrl };
      });
    } else if (isOpen) {
      untrack(() => {
        validationResult = null;
        checkKey = "";
        checkModelId = "";
      });
    }
  });

  const handleSubmit = async () => {
    if (!formData.name.trim() || !formData.prefix.trim() || !formData.baseUrl.trim()) return;
    submitting = true;
    try {
      const res = await fetch("/api/provider-nodes", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: formData.name,
          prefix: formData.prefix,
          ...(config.hasApiType ? { apiType: formData.apiType } : {}),
          baseUrl: formData.baseUrl,
          type: config.type,
        }),
      });
      const data = await res.json();
      if (res.ok) {
        onCreated(data.node);
        formData = initialFormData(config);
        checkKey = "";
        validationResult = null;
      }
    } catch (error) {
      console.log(`Error creating ${config.errorLabel} node:`, error);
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
          type: config.type,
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

<Modal {isOpen} title={config.title} {onClose}>
  <div class="flex flex-col gap-4">
    <Input
      label="Name"
      value={formData.name}
      onChange={(e) => (formData = { ...formData, name: e.target.value })}
      placeholder={config.namePlaceholder}
      hint="Required. A friendly label for this node."
    />
    <Input
      label="Prefix"
      value={formData.prefix}
      onChange={(e) => (formData = { ...formData, prefix: e.target.value })}
      placeholder={config.prefixPlaceholder}
      hint="Required. Used as the provider prefix for model IDs."
    />
    {#if config.hasApiType}
      <Select
        label="API Type"
        options={API_TYPE_OPTIONS}
        value={formData.apiType}
        onChange={(e) => (formData = { ...formData, apiType: e.target.value })}
      />
    {/if}
    <Input
      label="Base URL"
      value={formData.baseUrl}
      onChange={(e) => (formData = { ...formData, baseUrl: e.target.value })}
      placeholder={config.defaultBaseUrl}
      hint={config.baseUrlHint}
    />
    <Input
      label="API Key (for Check)"
      type="password"
      value={checkKey}
      onChange={(e) => (checkKey = e.target.value)}
    />
    <Input
      label="Model ID (optional)"
      value={checkModelId}
      onChange={(e) => (checkModelId = e.target.value)}
      placeholder={config.modelIdPlaceholder}
      hint="If provider lacks /models endpoint, enter a model ID to validate via chat/completions instead."
    />
    <div class="flex flex-col gap-3 sm:flex-row sm:items-center">
      <Button
        onClick={handleValidate}
        disabled={!checkKey || validating || !formData.baseUrl.trim()}
        variant="secondary"
        class="w-full sm:w-auto"
      >
        {validating ? "Checking..." : "Check"}
      </Button>
      {#if validationResult}
        {#if validationResult.valid}
          <Badge variant="success">Valid</Badge>
          {#if validationResult.method === "chat"}
            <span class="text-sm text-text-muted">(via inference test)</span>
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
    <div class="flex flex-col gap-2 sm:flex-row">
      <Button
        onClick={handleSubmit}
        fullWidth
        disabled={
          !formData.name.trim() ||
          !formData.prefix.trim() ||
          !formData.baseUrl.trim() ||
          submitting
        }
      >
        {submitting ? "Creating..." : "Create"}
      </Button>
      <Button onClick={onClose} variant="ghost" fullWidth>
        Cancel
      </Button>
    </div>
  </div>
</Modal>
