<script>
  import { Modal, Button, Input, OAuthModal } from "$lib/shared/components";

  const GITLAB_COM = "https://gitlab.com";

  function getRedirectUri() {
    if (typeof window === "undefined") return "http://localhost/callback";
    const port = window.location.port || (window.location.protocol === "https:" ? "443" : "80");
    return `http://localhost:${port}/callback`;
  }

  let { isOpen = false, providerInfo = null, onSuccess = undefined, onClose = undefined } = $props();

  let mode = $state(null); // null | "oauth" | "pat"
  let baseUrl = $state(GITLAB_COM);
  let clientId = $state("");
  let clientSecret = $state("");
  let pat = $state("");
  let loading = $state(false);
  let error = $state(null);
  let showOAuth = $state(false);
  let oauthMeta = $state(null);

  function reset() {
    mode = null;
    baseUrl = GITLAB_COM;
    clientId = "";
    clientSecret = "";
    pat = "";
    error = null;
    loading = false;
    showOAuth = false;
    oauthMeta = null;
  }

  function handleClose() {
    reset();
    onClose?.();
  }

  function handleOAuthStart() {
    if (!clientId.trim()) {
      error = "Client ID is required";
      return;
    }
    error = null;
    oauthMeta = {
      baseUrl: baseUrl.trim() || GITLAB_COM,
      clientId: clientId.trim(),
      clientSecret: clientSecret.trim(),
    };
    showOAuth = true;
  }

  async function handlePATSubmit() {
    if (!pat.trim()) {
      error = "Personal Access Token is required";
      return;
    }
    loading = true;
    error = null;
    try {
      const res = await fetch("/api/oauth/gitlab/pat", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ token: pat.trim(), baseUrl: baseUrl.trim() || GITLAB_COM }),
      });
      const data = await res.json();
      if (!res.ok) throw new Error(data.error || "Authentication failed");
      onSuccess?.();
      handleClose();
    } catch (err) {
      error = err.message;
    } finally {
      loading = false;
    }
  }
</script>

{#if isOpen}
  {#if showOAuth && oauthMeta}
    <OAuthModal
      isOpen
      provider="gitlab"
      {providerInfo}
      {oauthMeta}
      onSuccess={() => {
        onSuccess?.();
        handleClose();
      }}
      onClose={() => {
        showOAuth = false;
        oauthMeta = null;
      }}
    />
  {:else}
    <Modal {isOpen} title="Connect GitLab Duo" onClose={handleClose} size="lg">
      <div class="flex flex-col gap-4">
        {#if !mode}
          <p class="text-sm text-text-muted">
            Choose how to authenticate with GitLab Duo:
          </p>
          <div class="grid grid-cols-2 gap-3">
            <button
              type="button"
              onclick={() => (mode = "oauth")}
              class="flex flex-col items-center gap-2 p-4 rounded-lg border border-border hover:border-brand-500 hover:bg-brand-500/5 transition-colors text-left"
            >
              <span class="material-symbols-outlined text-2xl text-primary">lock_open</span>
              <div>
                <p class="text-sm font-medium">OAuth App</p>
                <p class="text-xs text-text-muted">Use a GitLab OAuth application</p>
              </div>
            </button>
            <button
              type="button"
              onclick={() => (mode = "pat")}
              class="flex flex-col items-center gap-2 p-4 rounded-lg border border-border hover:border-brand-500 hover:bg-brand-500/5 transition-colors text-left"
            >
              <span class="material-symbols-outlined text-2xl text-primary">key</span>
              <div>
                <p class="text-sm font-medium">Personal Access Token</p>
                <p class="text-xs text-text-muted">Use a GitLab PAT with api scope</p>
              </div>
            </button>
          </div>
        {/if}

        {#if mode === "oauth"}
          <p class="text-xs text-text-muted">
            Create an OAuth app at{" "}
            <a
              href={`${baseUrl.trim() || GITLAB_COM}/-/profile/applications`}
              target="_blank"
              rel="noreferrer"
              class="text-primary underline"
            >
              GitLab Applications
            </a>{" "}
            with redirect URI{" "}
            <code class="bg-sidebar px-1 rounded text-xs">{getRedirectUri()}</code>
          </p>
          <Input label="GitLab Base URL" value={baseUrl} onChange={(e) => (baseUrl = e.target.value)} placeholder={GITLAB_COM} />
          <Input label="Client ID" value={clientId} onChange={(e) => (clientId = e.target.value)} placeholder="Your OAuth application client ID" />
          <Input label="Client Secret (optional for PKCE)" value={clientSecret} onChange={(e) => (clientSecret = e.target.value)} placeholder="Leave empty for public PKCE app" />
          {#if error}
            <p class="text-sm text-red-500">{error}</p>
          {/if}
          <div class="flex gap-2">
            <Button onClick={handleOAuthStart} fullWidth disabled={!clientId.trim()}>
              Authorize
            </Button>
            <Button
              onClick={() => {
                mode = null;
                error = null;
              }}
              variant="ghost"
              fullWidth
            >
              Back
            </Button>
          </div>
        {/if}

        {#if mode === "pat"}
          <p class="text-xs text-text-muted">
            Create a PAT at{" "}
            <a
              href={`${baseUrl.trim() || GITLAB_COM}/-/user_settings/personal_access_tokens`}
              target="_blank"
              rel="noreferrer"
              class="text-primary underline"
            >
              GitLab Access Tokens
            </a>{" "}
            with scopes: <code class="bg-sidebar px-1 rounded text-xs">api</code>,{" "}
            <code class="bg-sidebar px-1 rounded text-xs">read_user</code>, and{" "}
            <code class="bg-sidebar px-1 rounded text-xs">ai_features</code>.
          </p>
          <Input label="GitLab Base URL" value={baseUrl} onChange={(e) => (baseUrl = e.target.value)} placeholder={GITLAB_COM} />
          <Input label="Personal Access Token" value={pat} onChange={(e) => (pat = e.target.value)} placeholder="glpat-xxxxxxxxxxxxxxxxxxxx" type="password" />
          {#if error}
            <p class="text-sm text-red-500">{error}</p>
          {/if}
          <div class="flex gap-2">
            <Button onClick={handlePATSubmit} fullWidth disabled={!pat.trim() || loading} {loading}>
              Connect
            </Button>
            <Button
              onClick={() => {
                mode = null;
                error = null;
              }}
              variant="ghost"
              fullWidth
            >
              Back
            </Button>
          </div>
        {/if}
      </div>
    </Modal>
  {/if}
{/if}
