<script>
  import { untrack } from "svelte";
  import { Button, Input, Modal } from "$lib/shared/components";

  let { isOpen = false, connection = null, credential = null, onClose, onSaved } = $props();

  let values = $state({});
  let saving = $state(false);
  let error = $state(null);

  let fields = $derived(credential?.fields || []);

  $effect(() => {
    if (!isOpen) return;
    const f = fields;
    untrack(() => {
      const initial = {};
      for (const field of f) initial[field.key] = "";
      values = initial;
      error = null;
    });
  });

  async function handleSave() {
    if (!connection?.id) return;
    const providerSpecificData = {};
    for (const field of fields) {
      const value = (values[field.key] || "").trim();
      if (!value) {
        if (field.required) {
          error = `${field.label} is required.`;
          return;
        }
        continue;
      }
      providerSpecificData[field.key] = value;
    }
    if (Object.keys(providerSpecificData).length === 0) {
      error = "Enter a value to save.";
      return;
    }

    saving = true;
    error = null;
    try {
      const res = await fetch(`/api/providers/${connection.id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerSpecificData }),
      });
      if (!res.ok) {
        const data = await res.json().catch(() => null);
        error = data?.error || `Save failed (HTTP ${res.status}).`;
        return;
      }
      onSaved?.();
      onClose?.();
    } catch {
      error = "Save failed. Check that the gateway is reachable.";
    } finally {
      saving = false;
    }
  }
</script>

{#snippet modalFooter()}
  <Button variant="ghost" onClick={onClose} disabled={saving}>Cancel</Button>
  <Button onClick={handleSave} loading={saving}>Save</Button>
{/snippet}

<Modal
  {isOpen}
  {onClose}
  title={credential?.title || "Credential"}
  size="sm"
  footer={modalFooter}
>
  <div class="space-y-3">
    {#if credential?.prompt}
      <p class="text-xs leading-relaxed text-text-muted">{credential.prompt}</p>
    {/if}
    {#each fields as field (field.key)}
      <Input
        label={field.label}
        type={field.secret ? "password" : "text"}
        placeholder={field.placeholder}
        hint={field.hint}
        value={values[field.key] || ""}
        onChange={(event) => (values = { ...values, [field.key]: event.target.value })}
        autocomplete="off"
        spellcheck={false}
        disabled={saving}
        required={field.required}
      />
    {/each}
    {#if error}
      <p class="text-xs text-red-500">{error}</p>
    {/if}
    {#if credential?.helpUrl}
      <a
        href={credential.helpUrl}
        target="_blank"
        rel="noopener noreferrer"
        class="inline-flex items-center gap-1 text-xs text-primary hover:underline"
      >
        {credential.helpLabel || "Where to get this key"}
        <span class="material-symbols-outlined text-[14px]">open_in_new</span>
      </a>
    {/if}
  </div>
</Modal>
