<script>
  import { Modal, Button } from "$lib/shared/components";

  let { isOpen = false, onSuccess = undefined, onClose = undefined } = $props();

  let cookie = $state("");
  let loading = $state(false);
  let error = $state(null);
  let success = $state(false);

  async function handleSubmit() {
    if (!cookie.trim()) {
      error = "Please paste your cookie";
      return;
    }

    loading = true;
    error = null;

    try {
      const res = await fetch("/api/oauth/iflow/cookie", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ cookie: cookie.trim() }),
      });

      const data = await res.json();

      if (!res.ok) {
        throw new Error(data.error || "Authentication failed");
      }

      success = true;
      setTimeout(() => {
        onSuccess?.();
        handleClose();
      }, 1500);
    } catch (err) {
      error = err.message;
    } finally {
      loading = false;
    }
  }

  function handleClose() {
    cookie = "";
    error = null;
    success = false;
    onClose?.();
  }
</script>

<Modal {isOpen} onClose={handleClose} title="iFlow Cookie Authentication">
  <div class="space-y-4">
    {#if success}
      <div class="text-center py-8">
        <div class="text-6xl mb-4">✅</div>
        <p class="text-lg font-medium text-text-primary">Authentication Successful!</p>
        <p class="text-sm text-text-muted mt-2">Fresh API key obtained</p>
      </div>
    {:else}
      <div class="space-y-2">
        <p class="text-sm text-text-muted">
          To get a fresh API key, paste your browser cookie from{" "}
          <a
            href="https://platform.iflow.cn"
            target="_blank"
            rel="noopener noreferrer"
            class="text-primary hover:underline"
          >
            platform.iflow.cn
          </a>
        </p>
        <div class="bg-surface-secondary p-3 rounded-lg text-xs space-y-2">
          <p class="font-medium text-text-primary">How to get cookie:</p>
          <ol class="list-decimal list-inside space-y-1 text-text-muted">
            <li>Open platform.iflow.cn in your browser</li>
            <li>Login to your account</li>
            <li>Open DevTools (F12) → Application/Storage → Cookies</li>
            <li>Copy the entire cookie string (must include BXAuth)</li>
            <li>Paste it below</li>
          </ol>
        </div>
      </div>

      <div class="space-y-2">
        <label class="block text-sm font-medium text-text-primary">
          Cookie String
        </label>
        <textarea
          value={cookie}
          oninput={(e) => (cookie = e.target.value)}
          placeholder="BXAuth=xxx; ..."
          class="w-full px-3 py-2 bg-surface-secondary border border-border rounded-lg text-sm text-text-primary placeholder-text-muted focus:outline-none focus:ring-2 focus:ring-primary resize-none"
          rows={4}
          disabled={loading}
        ></textarea>
      </div>

      {#if error}
        <div class="p-3 bg-error/10 border border-error/20 rounded-lg">
          <p class="text-sm text-error">{error}</p>
        </div>
      {/if}

      <div class="flex gap-3 pt-2">
        <Button variant="secondary" onClick={handleClose} disabled={loading} fullWidth>
          Cancel
        </Button>
        <Button onClick={handleSubmit} {loading} fullWidth>
          Authenticate
        </Button>
      </div>
    {/if}
  </div>
</Modal>
