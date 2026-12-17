<script>
  import { Button, Modal } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  const PLACEHOLDER = `[
  {
    "accessToken": "eyJhbGc...",
    "refreshToken": "rt_...",
    "idToken": "eyJhbGc...",
    "email": "user@example.com"
  }
]`;

  function normalizeToArray(parsed) {
    if (Array.isArray(parsed)) return parsed;
    if (parsed && typeof parsed === "object") {
      if (Array.isArray(parsed.accounts)) return parsed.accounts;
      return [parsed];
    }
    return null;
  }

  let { isOpen = false, onClose, onSuccess } = $props();

  let jsonText = $state("");
  let submitting = $state(false);
  let parseError = $state("");
  let result = $state(null);

  function handleClose() {
    if (submitting) return;
    jsonText = "";
    parseError = "";
    result = null;
    onClose?.();
  }

  async function handleSubmit() {
    parseError = "";
    result = null;

    const trimmed = jsonText.trim();
    if (!trimmed) return;

    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch (err) {
      parseError = `${translate("Invalid JSON")}: ${err.message}`;
      return;
    }

    const accounts = normalizeToArray(parsed);
    if (!accounts || accounts.length === 0) {
      parseError = translate("No accounts found in input");
      return;
    }

    submitting = true;
    try {
      const res = await fetch("/api/oauth/codex/bulk-import", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ accounts }),
      });
      const data = await res.json();
      if (!res.ok) {
        parseError = data?.error || `Request failed: ${res.status}`;
        return;
      }
      result = data;
      if (data.success > 0 && typeof onSuccess === "function") {
        onSuccess();
      }
    } catch (err) {
      parseError = err.message || translate("Request failed");
    } finally {
      submitting = false;
    }
  }

  let failedItems = $derived(result?.results?.filter((r) => !r.ok) || []);
</script>

<Modal {isOpen} title={translate("Bulk Add Codex Accounts")} onClose={handleClose}>
  <div class="flex flex-col gap-4">
    <p class="text-xs text-text-muted">
      {translate("Paste an array of codex account JSON objects. Each must include accessToken (and ideally refreshToken, idToken).")}
    </p>

    <textarea
      class="w-full rounded border border-accent/30 bg-sidebar p-2 text-sm font-mono resize-y min-h-[240px] focus:outline-none focus:ring-1 focus:ring-primary"
      placeholder={PLACEHOLDER}
      value={jsonText}
      oninput={(e) => (jsonText = e.currentTarget.value)}
      disabled={submitting}
    ></textarea>

    {#if parseError}
      <p class="text-xs text-red-500 break-words">{parseError}</p>
    {/if}

    {#if result}
      <div class="flex flex-col gap-2">
        <div
          class={`text-sm font-medium ${
            result.failed > 0 ? "text-amber-600 dark:text-amber-400" : "text-green-600 dark:text-green-400"
          }`}
        >
          ✓ {result.success} {translate("added")}
          {result.failed > 0 ? `, ✗ ${result.failed} ${translate("failed")}` : ""}
        </div>
        {#if failedItems.length > 0}
          <ul class="rounded border border-accent/20 bg-sidebar/50 p-2 text-xs font-mono max-h-40 overflow-y-auto">
            {#each failedItems as item (item.index)}
              <li class="text-red-700 dark:text-red-400">
                [{item.index}] {item.error}
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {/if}

    <div class="flex gap-2">
      <Button onClick={handleSubmit} fullWidth disabled={submitting || !jsonText.trim()}>
        {submitting ? translate("Importing...") : translate("Import All")}
      </Button>
      <Button onClick={handleClose} variant="ghost" fullWidth disabled={submitting}>
        {translate("Close")}
      </Button>
    </div>
  </div>
</Modal>
