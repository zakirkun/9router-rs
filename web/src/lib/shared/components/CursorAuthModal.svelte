<script>
  import { Modal, Button, Input } from "$lib/shared/components";

  let { isOpen = false, onSuccess = undefined, onClose = undefined } = $props();

  let accessToken = $state("");
  let machineId = $state("");
  let refreshToken = $state("");
  let dpopJwk = $state(null);
  let error = $state(null);
  let importing = $state(false);
  let autoDetecting = $state(false);
  let autoDetected = $state(false);
  let windowsManual = $state(false);

  async function runAutoDetect() {
    autoDetecting = true;
    error = null;
    autoDetected = false;
    windowsManual = false;

    try {
      const res = await fetch("/api/oauth/cursor/auto-import");
      const data = await res.json();

      if (data.found) {
        accessToken = data.accessToken;
        machineId = data.machineId;
        refreshToken = data.refreshToken || "";
        dpopJwk = data.dpopJwk || null;
        autoDetected = true;
      } else if (data.windowsManual) {
        windowsManual = true;
      } else {
        error = data.error || "Could not auto-detect tokens";
      }
    } catch {
      error = "Failed to auto-detect tokens";
    } finally {
      autoDetecting = false;
    }
  }

  $effect(() => {
    if (!isOpen) return;
    runAutoDetect();
  });

  async function handleImportToken() {
    if (!accessToken.trim()) {
      error = "Please enter an access token";
      return;
    }

    if (!machineId.trim()) {
      error = "Please enter a machine ID";
      return;
    }

    importing = true;
    error = null;

    try {
      const res = await fetch("/api/oauth/cursor/import", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          accessToken: accessToken.trim(),
          machineId: machineId.trim(),
          ...(refreshToken ? { refreshToken } : {}),
          ...(dpopJwk ? { dpopJwk } : {}),
        }),
      });

      const data = await res.json();

      if (!res.ok) {
        throw new Error(data.error || "Import failed");
      }

      onSuccess?.();
      onClose?.();
    } catch (err) {
      error = err.message;
    } finally {
      importing = false;
    }
  }
</script>

<Modal {isOpen} title="Connect Cursor IDE" {onClose}>
  <div class="flex flex-col gap-4">
    {#if autoDetecting}
      <div class="text-center py-6">
        <div class="size-16 mx-auto mb-4 rounded-full bg-primary/10 flex items-center justify-center">
          <span class="material-symbols-outlined text-3xl text-primary animate-spin">
            progress_activity
          </span>
        </div>
        <h3 class="text-lg font-semibold mb-2">Auto-detecting tokens...</h3>
        <p class="text-sm text-text-muted">Reading from Cursor IDE database</p>
      </div>
    {:else}
      {#if autoDetected}
        <div class="bg-green-50 dark:bg-green-900/20 p-3 rounded-lg border border-green-200 dark:border-green-800">
          <div class="flex gap-2">
            <span class="material-symbols-outlined text-green-600 dark:text-green-400">check_circle</span>
            <p class="text-sm text-green-800 dark:text-green-200">
              Tokens auto-detected from Cursor IDE successfully!
            </p>
          </div>
        </div>
      {/if}

      {#if windowsManual}
        <div class="bg-amber-50 dark:bg-amber-900/20 p-3 rounded-lg border border-amber-200 dark:border-amber-800 flex flex-col gap-2">
          <div class="flex gap-2 items-center">
            <span class="material-symbols-outlined text-amber-600 dark:text-amber-400">info</span>
            <p class="text-sm font-medium text-amber-800 dark:text-amber-200">
              Could not read Cursor database automatically.
            </p>
          </div>
          <p class="text-xs text-amber-600 dark:text-amber-300">
            Make sure Cursor IDE has been opened at least once, then click <strong>Retry</strong>. If the problem persists, paste your tokens manually below.
          </p>
          <Button onClick={runAutoDetect} variant="outline" fullWidth>
            Retry
          </Button>
        </div>
      {/if}

      {#if !autoDetected && !windowsManual && !error}
        <div class="bg-blue-50 dark:bg-blue-900/20 p-3 rounded-lg border border-blue-200 dark:border-blue-800">
          <div class="flex gap-2">
            <span class="material-symbols-outlined text-blue-600 dark:text-blue-400">info</span>
            <p class="text-sm text-blue-800 dark:text-blue-200">
              Cursor IDE not detected. Please paste your tokens manually.
            </p>
          </div>
        </div>
      {/if}

      <div>
        <label class="block text-sm font-medium mb-2">
          Access Token <span class="text-red-500">*</span>
        </label>
        <textarea
          value={accessToken}
          oninput={(e) => (accessToken = e.target.value)}
          placeholder="Access token will be auto-filled..."
          rows={3}
          class="w-full px-3 py-2 text-sm font-mono border border-border rounded-lg bg-background focus:outline-none focus:border-primary resize-none"
        ></textarea>
      </div>

      <div>
        <label class="block text-sm font-medium mb-2">
          Machine ID <span class="text-red-500">*</span>
        </label>
        <Input
          value={machineId}
          onChange={(e) => (machineId = e.target.value)}
          placeholder="Machine ID will be auto-filled..."
          className="font-mono text-sm"
        />
      </div>

      {#if error}
        <div class="bg-red-50 dark:bg-red-900/20 p-3 rounded-lg border border-red-200 dark:border-red-800">
          <p class="text-sm text-red-600 dark:text-red-400">{error}</p>
        </div>
      {/if}

      <div class="flex gap-2">
        <Button
          onClick={handleImportToken}
          fullWidth
          disabled={importing || !accessToken.trim() || !machineId.trim()}
        >
          {importing ? "Importing..." : "Import Token"}
        </Button>
        <Button onClick={onClose} variant="ghost" fullWidth>
          Cancel
        </Button>
      </div>
    {/if}
  </div>
</Modal>
