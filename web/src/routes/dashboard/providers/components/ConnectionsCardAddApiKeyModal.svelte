<script>
  import { Badge, Button, Modal, Select } from "$lib/shared/components";

  const NONE = "__none__";

  let {
    isOpen,
    provider = undefined,
    providerName = undefined,
    proxyPools = undefined,
    onSave,
    onClose,
  } = $props();

  let formData = $state({ name: "", apiKey: "", priority: 1, proxyPoolId: NONE });
  let validating = $state(false);
  let validationResult = $state(null);
  let saving = $state(false);

  const handleValidate = async () => {
    validating = true;
    try {
      const res = await fetch("/api/providers/validate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider, apiKey: formData.apiKey }),
      });
      const data = await res.json();
      validationResult = data.valid ? "success" : "failed";
    } catch { validationResult = "failed"; }
    finally { validating = false; }
  };

  const handleSubmit = async () => {
    if (!provider || !formData.apiKey) return;
    saving = true;
    try {
      let isValid = false;
      try {
        validating = true; validationResult = null;
        const res = await fetch("/api/providers/validate", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ provider, apiKey: formData.apiKey }),
        });
        const data = await res.json();
        isValid = !!data.valid;
        validationResult = isValid ? "success" : "failed";
      } catch { validationResult = "failed"; }
      finally { validating = false; }
      await onSave({
        name: formData.name,
        apiKey: formData.apiKey,
        priority: formData.priority,
        proxyPoolId: formData.proxyPoolId === NONE ? null : formData.proxyPoolId,
        testStatus: isValid ? "active" : "unknown",
      });
    } finally { saving = false; }
  };
</script>

{#if provider}
  <Modal {isOpen} title={`Add ${providerName || provider} API Key`} {onClose}>
    <div class="flex flex-col gap-4">
      <div>
        <label class="text-xs text-text-muted mb-1 block">Name</label>
        <input class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary" value={formData.name} oninput={(e) => (formData = { ...formData, name: e.target.value })} placeholder="Production Key" />
      </div>
      <div class="flex gap-2">
        <div class="flex-1">
          <label class="text-xs text-text-muted mb-1 block">API Key</label>
          <input type="password" class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary" value={formData.apiKey} oninput={(e) => (formData = { ...formData, apiKey: e.target.value })} />
        </div>
        <div class="pt-6">
          <Button onClick={handleValidate} disabled={!formData.apiKey || validating || saving} variant="secondary">
            {validating ? "Checking..." : "Check"}
          </Button>
        </div>
      </div>
      {#if validationResult}
        <Badge variant={validationResult === "success" ? "success" : "error"}>
          {validationResult === "success" ? "Valid" : "Invalid"}
        </Badge>
      {/if}
      <div>
        <label class="text-xs text-text-muted mb-1 block">Priority</label>
        <input type="number" class="w-full px-3 py-2 text-sm border border-border rounded-lg bg-background focus:outline-none focus:border-primary" value={formData.priority} oninput={(e) => (formData = { ...formData, priority: Number.parseInt(e.target.value) || 1 })} />
      </div>
      <Select
        label="Proxy Pool"
        value={formData.proxyPoolId}
        onChange={(e) => (formData = { ...formData, proxyPoolId: e.target.value })}
        options={[{ value: NONE, label: "None" }, ...(proxyPools || []).map((p) => ({ value: p.id, label: p.name }))]}
      />
      <div class="flex gap-2">
        <Button onClick={handleSubmit} fullWidth disabled={!formData.name || !formData.apiKey || saving}>
          {saving ? "Saving..." : "Save"}
        </Button>
        <Button onClick={onClose} variant="ghost" fullWidth>Cancel</Button>
      </div>
    </div>
  </Modal>
{/if}
