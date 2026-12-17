<script>
  import { untrack } from "svelte";
  import { Modal, Button, Input } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  /**
   * Kiro Social OAuth Modal (Google/GitHub)
   * Handles manual callback URL flow for social login
   */
  let {
    isOpen = false,
    provider = undefined,
    onSuccess = undefined,
    onClose = undefined,
  } = $props();

  let step = $state("loading"); // loading | input | success | error
  let authUrl = $state("");
  let authData = $state(null);
  let callbackUrl = $state("");
  let error = $state(null);
  const clip = useCopyToClipboard();
  let openedRef = false;

  // Reset auto-open guard when modal closes so it can re-open next session.
  $effect(() => {
    if (!isOpen) openedRef = false;
  });

  // Initialize auth flow
  $effect(() => {
    const open = isOpen;
    const prov = provider;
    if (!open || !prov) return;

    untrack(() => {
      const initAuth = async () => {
        try {
          error = null;
          step = "loading";

          const res = await fetch(`/api/oauth/kiro/social-authorize?provider=${prov}`);
          const data = await res.json();

          if (!res.ok) {
            throw new Error(data.error);
          }

          authData = data;
          authUrl = data.authUrl;
          step = "input";

          // Auto-open browser once per modal session.
          if (!openedRef) {
            openedRef = true;
            window.open(data.authUrl, "_blank");
          }
        } catch (err) {
          error = err.message;
          step = "error";
        }
      };

      initAuth();
    });
  });

  const handleManualSubmit = async () => {
    try {
      error = null;

      // Parse callback URL - can be either kiro:// or http://localhost format
      let url;
      try {
        url = new URL(callbackUrl);
      } catch (e) {
        // If URL parsing fails, might be malformed
        throw new Error("Invalid callback URL format");
      }

      const code = url.searchParams.get("code");
      const state = url.searchParams.get("state");
      const errorParam = url.searchParams.get("error");

      if (errorParam) {
        throw new Error(url.searchParams.get("error_description") || errorParam);
      }

      if (!code) {
        throw new Error("No authorization code found in URL");
      }

      // Exchange code for tokens
      const res = await fetch("/api/oauth/kiro/social-exchange", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          code,
          codeVerifier: authData.codeVerifier,
          provider,
        }),
      });

      const data = await res.json();
      if (!res.ok) throw new Error(data.error);

      step = "success";
      onSuccess?.();
    } catch (err) {
      error = err.message;
      step = "error";
    }
  };

  const providerName = $derived(provider === "google" ? "Google" : "GitHub");
</script>

<Modal {isOpen} title={`Connect Kiro via ${providerName}`} {onClose} size="lg">
  <div class="flex flex-col gap-4">
    <!-- Loading -->
    {#if step === "loading"}
      <div class="text-center py-6">
        <div class="size-16 mx-auto mb-4 rounded-full bg-brand-500/10 flex items-center justify-center">
          <span class="material-symbols-outlined text-3xl text-primary animate-spin">
            progress_activity
          </span>
        </div>
        <h3 class="text-lg font-semibold mb-2">Initializing...</h3>
        <p class="text-sm text-text-muted">
          Setting up {providerName} authentication
        </p>
      </div>
    {/if}

    <!-- Manual Input Step -->
    {#if step === "input"}
      <div class="space-y-4">
        <div>
          <p class="text-sm font-medium mb-2">Step 1: Open this URL in your browser</p>
          <div class="flex gap-2">
            <Input value={authUrl} readonly class="flex-1 font-mono text-xs" />
            <Button
              variant="secondary"
              icon={clip.copied === "auth_url" ? "check" : "content_copy"}
              onclick={() => clip.copy(authUrl, "auth_url")}
            >
              Copy
            </Button>
          </div>
        </div>

        <div>
          <p class="text-sm font-medium mb-2">Step 2: Paste the callback URL here</p>
          <p class="text-xs text-text-muted mb-2">
            After authorization, copy the full URL from your browser address bar.
          </p>
          <Input
            value={callbackUrl}
            oninput={(e) => (callbackUrl = e.target.value)}
            placeholder="kiro://kiro.kiroAgent/authenticate-success?code=..."
            class="font-mono text-xs"
          />
        </div>
      </div>

      <div class="flex gap-2">
        <Button onclick={handleManualSubmit} fullWidth disabled={!callbackUrl}>
          Connect
        </Button>
        <Button onclick={onClose} variant="ghost" fullWidth>
          Cancel
        </Button>
      </div>
    {/if}

    <!-- Success -->
    {#if step === "success"}
      <div class="text-center py-6">
        <div class="size-16 mx-auto mb-4 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center">
          <span class="material-symbols-outlined text-3xl text-green-600">check_circle</span>
        </div>
        <h3 class="text-lg font-semibold mb-2">Connected Successfully!</h3>
        <p class="text-sm text-text-muted mb-4">
          Your Kiro account via {providerName} has been connected.
        </p>
        <Button onclick={onClose} fullWidth>
          Done
        </Button>
      </div>
    {/if}

    <!-- Error -->
    {#if step === "error"}
      <div class="text-center py-6">
        <div class="size-16 mx-auto mb-4 rounded-full bg-red-100 dark:bg-red-900/30 flex items-center justify-center">
          <span class="material-symbols-outlined text-3xl text-red-600">error</span>
        </div>
        <h3 class="text-lg font-semibold mb-2">Connection Failed</h3>
        <p class="text-sm text-red-600 mb-4">{error}</p>
        <div class="flex gap-2">
          <Button onclick={() => (step = "input")} variant="secondary" fullWidth>
            Try Again
          </Button>
          <Button onclick={onClose} variant="ghost" fullWidth>
            Cancel
          </Button>
        </div>
      </div>
    {/if}
  </div>
</Modal>
