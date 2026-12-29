<script>
  import { onMount } from "svelte";
  import Card from "$lib/shared/components/Card.svelte";
  import Button from "$lib/shared/components/Button.svelte";
  import Input from "$lib/shared/components/Input.svelte";
  import { APP_CONFIG } from "$lib/shared/constants/config";

  let password = $state("");
  let error = $state("");
  let resetHint = $state("");
  let retryAfter = $state(0);
  let loading = $state(false);
  let hasPassword = $state(null);
  let authMode = $state("password");
  let ssoType = $state("oidc");
  let oidcConfigured = $state(false);
  let oidcLoginLabel = $state("Sign in with OIDC");
  let samlConfigured = $state(false);
  let samlLoginLabel = $state("Sign in with SAML SSO");
  let mustChange = $state(false);
  let newPassword = $state("");

  // Countdown for rate-limit
  $effect(() => {
    if (retryAfter <= 0) return;
    const id = setInterval(() => {
      retryAfter = retryAfter > 0 ? retryAfter - 1 : 0;
    }, 1000);
    return () => clearInterval(id);
  });

  onMount(() => {
    async function checkAuth() {
      const controller = new AbortController();
      const timeoutId = setTimeout(() => controller.abort(), 5000);
      const baseUrl = typeof window !== "undefined" ? window.location.origin : "";

      try {
        const res = await fetch(`${baseUrl}/api/auth/status`, {
          signal: controller.signal,
        });
        clearTimeout(timeoutId);

        if (res.ok) {
          const data = await res.json();
          if (data.authenticated === true || data.requireLogin === false) {
            window.location.assign("/dashboard");
            return;
          }
          hasPassword = !!data.hasPassword;
          authMode = data.authMode || "password";
          ssoType = data.ssoType || "oidc";
          oidcConfigured = data.oidcConfigured === true;
          oidcLoginLabel = data.oidcLoginLabel || "Sign in with OIDC";
          samlConfigured = data.samlConfigured === true;
          samlLoginLabel = data.samlLoginLabel || "Sign in with SAML SSO";
        } else {
          // Safe fallback on non-OK response to avoid infinite loading state.
          hasPassword = true;
        }
      } catch {
        clearTimeout(timeoutId);
        hasPassword = true;
      }
    }
    checkAuth();
  });

  async function handleLogin(e) {
    e.preventDefault();
    loading = true;
    error = "";
    resetHint = "";

    try {
      const res = await fetch("/api/auth/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ password }),
      });

      if (res.ok) {
        const data = await res.json();
        if (data.mustChangePassword) {
          mustChange = true;
          return;
        }
        window.location.assign("/dashboard");
      } else {
        const data = await res.json();
        error = data.error || "Invalid password";
        if (data.resetHint) resetHint = data.resetHint;
        if (data.retryAfter) retryAfter = Number(data.retryAfter);
      }
    } catch {
      error = "An error occurred. Please try again.";
    } finally {
      loading = false;
    }
  }

  // Force a new password before entering the dashboard (default + remote).
  async function handleSetNewPassword(e) {
    e.preventDefault();
    loading = true;
    error = "";
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ currentPassword: password, newPassword }),
      });
      if (res.ok) {
        window.location.assign("/dashboard");
      } else {
        const data = await res.json();
        error = data.error || "Failed to set password";
      }
    } catch {
      error = "An error occurred. Please try again.";
    } finally {
      loading = false;
    }
  }

  function handleOidcLogin() {
    window.location.href = "/api/auth/oidc/start";
  }

  function handleSamlLogin() {
    window.location.href = "/api/auth/saml/start";
  }

  const isSsoEnabled = $derived(["sso", "oidc", "saml", "both"].includes(authMode));
  const activeSsoType = $derived(ssoType || (authMode === "saml" ? "saml" : "oidc"));

  const samlAvailable = $derived(isSsoEnabled && activeSsoType === "saml" && samlConfigured);
  const oidcAvailable = $derived(isSsoEnabled && activeSsoType === "oidc" && oidcConfigured);
  const ssoAvailable = $derived(samlAvailable || oidcAvailable);

  const passwordAvailable = $derived(authMode === "password" || authMode === "both" || !ssoAvailable);
</script>

{#if hasPassword === null}
  <div class="min-h-dvh flex items-center justify-center bg-bg lg-app-shell p-4">
    <div class="text-center">
      <div class="inline-block animate-spin rounded-full h-8 w-8 border-b-2 border-primary"></div>
      <p class="text-text-muted mt-4">Loading...</p>
    </div>
  </div>
{:else}
  <div class="min-h-dvh bg-bg lg-stage lg-app-shell text-text-main relative overflow-hidden">
    <div class="relative z-10 mx-auto grid min-h-dvh w-full max-w-6xl items-center gap-12 px-5 py-10 sm:px-8 lg:grid-cols-[1fr_420px]">
      <div class="hidden h-full flex-col justify-between self-stretch py-4 lg:flex">
        <a href="/landing" class="flex items-center gap-3 self-start">
          <span class="flex size-9 items-center justify-center rounded-[12px] bg-gradient-to-br from-brand-500 to-brand-700 text-white shadow-[var(--shadow-soft)]">
            <span aria-hidden="true" class="material-symbols-outlined text-[20px]">hub</span>
          </span>
          <span class="text-lg font-semibold tracking-tight text-text-main">9Router</span>
          <span class="font-mono text-[11px] text-text-muted">v{APP_CONFIG.version}</span>
        </a>

        <div class="max-w-lg">
          <p class="text-sm font-medium text-primary">Self-hosted AI gateway</p>
          <h1 class="mt-4 text-4xl font-semibold leading-[1.08] tracking-tight text-text-main">
            One endpoint for every AI provider.
          </h1>
          <p class="mt-4 max-w-md text-sm leading-relaxed text-text-muted">
            Sign in to manage providers, API keys, organizations, combos, and usage from the embedded dashboard.
          </p>
        </div>

        <div class="flex items-center gap-5 text-xs text-text-muted">
          <a href="/status" class="hover:text-text-main transition-colors">Public Model Status</a>
          <a href="/landing" class="hover:text-text-main transition-colors">Overview</a>
        </div>
      </div>

      <div class="w-full max-w-md mx-auto lg:mx-0">
        <div class="mb-6 text-center lg:hidden">
          <a href="/landing" class="inline-flex items-center gap-3">
            <span class="flex size-9 items-center justify-center rounded-[12px] bg-gradient-to-br from-brand-500 to-brand-700 text-white shadow-[var(--shadow-soft)]">
              <span aria-hidden="true" class="material-symbols-outlined text-[20px]">hub</span>
            </span>
            <span class="text-2xl font-bold tracking-tight text-primary">9Router</span>
          </a>
          <p class="mt-3 text-sm text-text-muted">
            {samlAvailable
              ? "Sign in with SAML 2.0 Single Sign-On"
              : oidcAvailable
                ? "Sign in with your OIDC provider to access the dashboard"
                : "Enter your password to access the dashboard"}
          </p>
        </div>

        <div class="hidden lg:block mb-5">
          <h2 class="text-xl font-semibold tracking-tight text-text-main">Sign in</h2>
          <p class="mt-1 text-sm text-text-muted">
            {samlAvailable
              ? "Sign in with SAML 2.0 Single Sign-On"
              : oidcAvailable
                ? "Sign in with your OIDC provider to access the dashboard"
                : "Enter your password to access the dashboard"}
          </p>
        </div>

      <Card>
        {#if mustChange}
          <form onsubmit={handleSetNewPassword} class="flex flex-col gap-4">
            <p class="text-sm text-amber-700 dark:text-amber-400 text-center">
              Set a new password before accessing the dashboard remotely.
            </p>
            <Input
              label="New password"
              type="password"
              autocomplete="new-password"
              placeholder="Enter new password"
              value={newPassword}
              onChange={(e) => (newPassword = e.target.value)}
              required
              autofocus
              {error}
            />
            <Button type="submit" variant="primary" className="w-full" {loading} disabled={!newPassword}>
              Set password
            </Button>
          </form>
        {:else}
          <div class="flex flex-col gap-4">
            {#if samlAvailable}
              <Button type="button" variant={passwordAvailable ? "secondary" : "primary"} className="w-full" onClick={handleSamlLogin}>
                {samlLoginLabel}
              </Button>
            {/if}

            {#if oidcAvailable}
              <Button type="button" variant={passwordAvailable ? "secondary" : "primary"} className="w-full" onClick={handleOidcLogin}>
                {oidcLoginLabel}
              </Button>
            {/if}

            {#if ssoAvailable && passwordAvailable}
              <div class="h-px bg-border/60"></div>
            {/if}

            {#if passwordAvailable}
              <form onsubmit={handleLogin} class="flex flex-col gap-4">
                {#if isSsoEnabled && !ssoAvailable}
                  <p class="text-xs text-amber-700 dark:text-amber-400 text-center">
                    {activeSsoType === "saml" ? "SAML SSO" : "OIDC"} login is enabled, but configuration is incomplete. Password login is still available for recovery.
                  </p>
                {/if}

                {#if authMode === "both" && ssoAvailable}
                  <p class="text-xs text-text-muted text-center">
                    Password and {activeSsoType === "saml" ? "SAML SSO" : "OIDC"} login are both enabled.
                  </p>
                {/if}

                <div class="flex flex-col gap-2">
                  <Input
                    label="Password"
                    type="password"
                    autocomplete="current-password"
                    placeholder="Enter password"
                    value={password}
                    onChange={(e) => (password = e.target.value)}
                    required
                    autofocus={!oidcAvailable}
                    {error}
                  />
                  {#if retryAfter > 0}
                    <p role="status" class="text-xs text-amber-700 dark:text-amber-400">
                      Locked. Retry in <span class="font-mono">{retryAfter}s</span>.
                    </p>
                  {/if}
                  {#if resetHint}
                    <p class="text-xs text-text-muted">
                      Forgot password? Open <code class="bg-sidebar px-1 rounded">9router</code> CLI on the host → <b>Settings</b> → <b>Reset Password to Default</b>.
                    </p>
                  {/if}
                </div>

                <Button
                  type="submit"
                  variant="primary"
                  className="w-full"
                  {loading}
                  disabled={retryAfter > 0}
                >
                  {retryAfter > 0 ? `Wait ${retryAfter}s` : "Login"}
                </Button>

                <p class="text-xs text-center text-text-muted mt-2">
                  Default password is <code class="bg-sidebar px-1 rounded">123456</code>
                </p>
                {#if hasPassword === false}
                  <p class="text-xs text-center text-amber-700 dark:text-amber-400">
                    Security risk: no password set. You will be asked to set one when logging in remotely.
                  </p>
                {/if}
              </form>
            {:else if error}
              <p role="alert" class="text-xs text-red-700 dark:text-red-400">{error}</p>
            {/if}
          </div>
        {/if}
      </Card>

      <div class="mt-5 text-center">
        <a
          href="/status"
          class="inline-flex items-center gap-1.5 text-xs font-medium text-text-muted hover:text-primary transition-colors"
        >
          <span aria-hidden="true" class="material-symbols-outlined text-[15px]">monitoring</span>
          <span>View Public Model Status</span>
        </a>
      </div>
      </div>
    </div>
  </div>
{/if}
