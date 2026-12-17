<script>
  import { Modal, Button } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  const PLACEHOLDER = `[
  {
    "access_token": "eyJ0eXAiOiJhdCtqd3Qi...",
    "refresh_token": "LZhriF9bf88pPykpXCuZ9...",
    "id_token": "eyJ0eXAiOiJKV1QiLCJhbGci...",
    "email": "account1@example.com"
  },
  {
    "access_token": "eyJ0eXAiOiJhdCtqd3Qi...",
    "refresh_token": "LZhriF9bf88pPykpXCuZ9...",
    "id_token": "eyJ0eXAiOiJKV1QiLCJhbGci...",
    "email": "account2@example.com"
  }
]`;

  function parseAccountsInput(rawText) {
    const trimmed = rawText.trim();
    if (!trimmed) return [];

    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch (initialErr) {
      try {
        let fixed = trimmed;
        if (!fixed.startsWith("[")) {
          fixed = fixed.replace(/\}\s*,\s*\{/g, "},{").replace(/\}\s*\{/g, "},{");
          if (fixed.endsWith(",")) fixed = fixed.slice(0, -1);
          fixed = `[${fixed}]`;
        }
        parsed = JSON.parse(fixed);
      } catch {
        throw initialErr;
      }
    }

    if (Array.isArray(parsed)) {
      return parsed;
    }
    if (parsed && typeof parsed === "object") {
      if (Array.isArray(parsed.accounts)) return parsed.accounts;
      return [parsed];
    }

    throw new Error("Input must be a JSON object or array of objects");
  }

  let { isOpen = false, onClose, onSuccess } = $props();

  let jsonText = $state("");
  let submitting = $state(false);
  let parseError = $state("");
  let result = $state(null);
  let isDragging = $state(false);
  let fileCountInfo = $state(null);
  let fileInputEl = $state(null);

  function handleClose() {
    if (submitting) return;
    jsonText = "";
    parseError = "";
    result = null;
    fileCountInfo = null;
    isDragging = false;
    onClose?.();
  }

  async function processFiles(files) {
    if (!files || files.length === 0) return;
    parseError = "";
    const jsonFiles = Array.from(files).filter(
      (file) => file.name.endsWith(".json") || file.type === "application/json" || file.type === ""
    );

    if (jsonFiles.length === 0) {
      parseError = translate("Please select valid .json files");
      return;
    }

    try {
      const allAccounts = [];
      for (const file of jsonFiles) {
        const text = await file.text();
        const accountsFromFile = parseAccountsInput(text);
        if (Array.isArray(accountsFromFile)) {
          allAccounts.push(...accountsFromFile);
        } else if (accountsFromFile) {
          allAccounts.push(accountsFromFile);
        }
      }

      if (allAccounts.length === 0) {
        parseError = translate("No accounts found in selected files");
        return;
      }

      jsonText = JSON.stringify(allAccounts, null, 2);
      fileCountInfo = {
        filesCount: jsonFiles.length,
        accountsCount: allAccounts.length,
      };
    } catch (err) {
      parseError = `${translate("Error reading files")}: ${err.message}`;
    }
  }

  function handleFileInputChange(e) {
    processFiles(e.currentTarget.files);
    if (e.currentTarget) e.currentTarget.value = "";
  }

  function handleDragOver(e) {
    e.preventDefault();
    isDragging = true;
  }

  function handleDragLeave(e) {
    e.preventDefault();
    isDragging = false;
  }

  function handleDrop(e) {
    e.preventDefault();
    isDragging = false;
    if (e.dataTransfer?.files?.length > 0) {
      processFiles(e.dataTransfer.files);
    }
  }

  async function handleSubmit() {
    parseError = "";
    result = null;

    let accounts;
    try {
      accounts = parseAccountsInput(jsonText);
    } catch (err) {
      parseError = `${translate("Invalid JSON")}: ${err.message}`;
      return;
    }

    if (!accounts || accounts.length === 0) {
      parseError = translate("No accounts found in input");
      return;
    }

    submitting = true;
    try {
      const res = await fetch("/api/oauth/grok-cli/bulk-import", {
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

<Modal {isOpen} title={translate("Bulk Add Grok CLI Accounts")} onClose={handleClose}>
  <div class="flex flex-col gap-4">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <p class="text-xs text-text-muted">
        {translate("Upload multiple .json files or paste JSON array / object.")}
      </p>
      <input
        bind:this={fileInputEl}
        type="file"
        accept=".json,application/json"
        multiple
        class="hidden"
        onchange={handleFileInputChange}
      />
      <Button
        type="button"
        size="sm"
        variant="secondary"
        icon="upload_file"
        onClick={() => fileInputEl?.click()}
        disabled={submitting}
      >
        {translate("Upload JSON Files")}
      </Button>
    </div>

    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      ondragover={handleDragOver}
      ondragleave={handleDragLeave}
      ondrop={handleDrop}
      class={`relative rounded border transition-colors ${
        isDragging
          ? "border-primary bg-primary/10 ring-2 ring-primary/30"
          : "border-accent/30 bg-sidebar"
      }`}
    >
      <textarea
        class="w-full rounded bg-transparent p-2.5 text-sm font-mono resize-y min-h-[240px] focus:outline-none focus:ring-1 focus:ring-primary"
        placeholder={PLACEHOLDER}
        value={jsonText}
        oninput={(e) => {
          jsonText = e.currentTarget.value;
          fileCountInfo = null;
        }}
        disabled={submitting}
      ></textarea>

      {#if isDragging}
        <div class="absolute inset-0 flex flex-col items-center justify-center bg-sidebar/90 rounded pointer-events-none backdrop-blur-xs">
          <span class="material-symbols-outlined text-3xl text-primary mb-1">upload_file</span>
          <span class="text-sm font-medium text-primary">
            {translate("Drop .json files here")}
          </span>
        </div>
      {/if}
    </div>

    {#if fileCountInfo}
      <div class="flex items-center gap-1.5 text-xs text-green-600 dark:text-green-400 font-medium bg-green-500/10 border border-green-500/20 px-2.5 py-1.5 rounded">
        <span class="material-symbols-outlined text-sm">check_circle</span>
        <span>
          {translate("Loaded")} {fileCountInfo.accountsCount} {translate("account(s) from")}{" "}
          {fileCountInfo.filesCount} {translate("file(s)")}
        </span>
      </div>
    {/if}

    {#if parseError}
      <p class="text-xs text-red-500 break-words">{parseError}</p>
    {/if}

    {#if result && result.failed > 0}
      <div class="flex flex-col gap-2">
        <div class="text-sm font-medium text-amber-600 dark:text-amber-400">
          ✗ {result.failed} {translate("failed")}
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
