<script>
  import { Modal, Button, Input } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  let { isOpen = false, providerInfo = null, onSuccess = undefined, onClose = undefined } = $props();

  let phase = $state("booting"); // booting | ide-found | browser | importing | success | error
  let ideSession = $state(null);
  let authData = $state(null);
  let callbackUrl = $state("");
  let error = $state(null);
  let busy = $state(false);
  let popup = null;
  let flow = { proxyStarted: false, stopSent: false };
  let opened = false;
  let pollAbort = false;
  const clip = useCopyToClipboard();

  function stopOwnedProxy() {
    if (flow.proxyStarted && !flow.stopSent) {
      flow.stopSent = true;
      fetch("/api/oauth/zed/stop-proxy").catch(() => {});
    }
  }

  function finishSuccess() {
    phase = "success";
    onSuccess?.();
    setTimeout(() => onClose?.(), 600);
  }

  async function importIdeSession(session) {
    if (!session?.accessToken || !session?.userId) return;
    busy = true;
    error = null;
    phase = "importing";
    try {
      const res = await fetch("/api/oauth/zed/import", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          accessToken: session.accessToken,
          userId: session.userId,
          ...(session.systemId ? { systemId: session.systemId } : {}),
        }),
      });
      const data = await res.json();
      if (!res.ok) throw new Error(data.error || "Import failed");
      stopOwnedProxy();
      finishSuccess();
    } catch (err) {
      error = err.message;
      phase = "ide-found";
    } finally {
      busy = false;
    }
  }

  async function startBrowserFlow() {
    error = null;
    authData = null;
    callbackUrl = "";
    flow = { proxyStarted: false, stopSent: false };
    pollAbort = false;

    try {
      const startRes = await fetch("/api/oauth/zed/start-proxy");
      const startData = await startRes.json();
      if (!startRes.ok || !startData.success || !startData.callbackUrl) {
        throw new Error(startData.reason || startData.error || "Failed to start Zed callback server");
      }
      flow.proxyStarted = true;
      flow.stopSent = false;
      if (!isOpen) {
        stopOwnedProxy();
        return;
      }

      const authorizeUrl = new URL("/api/oauth/zed/authorize", window.location.origin);
      authorizeUrl.searchParams.set("redirect_uri", startData.callbackUrl);
      const authRes = await fetch(authorizeUrl);
      const nextAuth = await authRes.json();
      if (!authRes.ok) {
        stopOwnedProxy();
        throw new Error(nextAuth.error || "Failed to start Zed authorization");
      }
      if (!isOpen) {
        stopOwnedProxy();
        return;
      }

      const regBody = { state: nextAuth.state };
      if (nextAuth.codeVerifier) regBody.codeVerifier = nextAuth.codeVerifier;
      if (nextAuth.systemId) regBody.systemId = nextAuth.systemId;
      const regRes = await fetch("/api/oauth/zed/register-session", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(regBody),
      });
      let regData = null;
      try {
        regData = await regRes.json();
      } catch {
        regData = null;
      }
      if (!regRes.ok || regData?.success === false) {
        stopOwnedProxy();
        throw new Error(regData?.error || "Failed to register Zed login session");
      }
      if (!isOpen) return;

      authData = nextAuth;
      phase = phase === "ide-found" || phase === "importing" ? phase : "browser";
      popup = window.open(nextAuth.authUrl, "oauth_popup_zed", "width=600,height=700");
    } catch (err) {
      if (!isOpen) return;
      error = err.message;
      phase = phase === "ide-found" ? phase : "browser";
    }
  }

  $effect(() => {
    if (!isOpen) {
      opened = false;
      pollAbort = true;
      stopOwnedProxy();
      flow = { proxyStarted: false, stopSent: false };
      if (popup && !popup.closed) {
        try {
          popup.close();
        } catch {
          // ignore
        }
      }
      return;
    }
    if (opened) return;
    opened = true;
    phase = "booting";
    ideSession = null;
    authData = null;
    callbackUrl = "";
    error = null;
    busy = false;
    pollAbort = false;
    flow = { proxyStarted: false, stopSent: false };

    let cancelled = false;

    (async () => {
      const browserPromise = startBrowserFlow();

      try {
        const res = await fetch("/api/oauth/zed/auto-import", {
          signal: AbortSignal.timeout(12000),
        });
        const data = await res.json();
        if (cancelled || !isOpen) return;

        if (data.found && data.accessToken && data.userId) {
          const session = {
            accessToken: data.accessToken,
            userId: String(data.userId),
            systemId: data.systemId || "",
          };
          ideSession = session;
          await importIdeSession(session);
          return;
        }
      } catch {
        // Fall through to browser UI
      }

      if (cancelled || !isOpen) return;
      await browserPromise;
      if (!cancelled && isOpen) phase = "browser";
    })();

    return () => {
      cancelled = true;
    };
  });

  $effect(() => {
    const stateParam = authData?.state;
    if (!stateParam) return;
    if (phase === "importing" || phase === "success") return;

    let cancelled = false;
    let attempts = 0;
    const MAX_ATTEMPTS = 200;
    let timerId = null;

    const tick = async () => {
      if (cancelled || pollAbort || !isOpen) return;
      attempts += 1;
      try {
        const res = await fetch(`/api/oauth/zed/poll-status?state=${encodeURIComponent(stateParam)}`);
        const data = await res.json();
        if (cancelled || pollAbort) return;
        if (data.status === "done") {
          pollAbort = true;
          stopOwnedProxy();
          finishSuccess();
          return;
        }
        if (data.status === "error") {
          pollAbort = true;
          error = data.error || "Authentication failed";
          phase = "error";
          return;
        }
      } catch {
        // keep polling
      }
      if (attempts >= MAX_ATTEMPTS) {
        error = "Authentication timeout";
        phase = "error";
        return;
      }
      timerId = setTimeout(tick, 1500);
    };

    timerId = setTimeout(tick, 1500);
    return () => {
      cancelled = true;
      if (timerId) clearTimeout(timerId);
    };
  });

  async function handleManualCallback() {
    const input = callbackUrl.trim();
    if (!input) return;
    busy = true;
    error = null;
    try {
      const res = await fetch("/api/oauth/zed/exchange", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          code: input,
          state: authData?.state,
          ...(authData?.redirectUri ? { redirectUri: authData.redirectUri } : {}),
          ...(authData?.codeVerifier ? { codeVerifier: authData.codeVerifier } : {}),
          ...(authData?.systemId ? { systemId: authData.systemId } : {}),
        }),
      });
      const data = await res.json();
      if (!res.ok) throw new Error(data.error || "Exchange failed");
      pollAbort = true;
      stopOwnedProxy();
      finishSuccess();
    } catch (err) {
      error = err.message;
      phase = "error";
    } finally {
      busy = false;
    }
  }

  function handleClose() {
    pollAbort = true;
    stopOwnedProxy();
    onClose?.();
  }

  const title = $derived(`Connect ${providerInfo?.name || "Zed"}`);
  const showBrowserUi = $derived(phase === "browser" || phase === "error" || phase === "ide-found");
</script>

<Modal {isOpen} {title} onClose={handleClose} size="lg">
  <div class="flex flex-col gap-4">
    {#if phase === "booting" || phase === "importing"}
      <div class="flex items-center gap-2 px-3 py-2 border border-border rounded-lg bg-sidebar/50">
        <span class="material-symbols-outlined text-base text-primary animate-spin">
          progress_activity
        </span>
        <span class="text-sm">
          {phase === "importing"
            ? "Importing session from Zed IDE…"
            : "Detecting Zed IDE session…"}
        </span>
      </div>
    {/if}

    {#if phase === "ide-found" && ideSession}
      <div class="space-y-3">
        <div class="bg-green-50 dark:bg-green-900/20 p-3 rounded-lg border border-green-200 dark:border-green-800">
          <div class="flex gap-2">
            <span class="material-symbols-outlined text-green-600 dark:text-green-400">
              check_circle
            </span>
            <p class="text-sm text-green-800 dark:text-green-200">
              Zed IDE session detected (user {ideSession.userId}). Import failed — retry or use browser sign-in below.
            </p>
          </div>
        </div>
        <Button onClick={() => importIdeSession(ideSession)} fullWidth disabled={busy}>
          {busy ? "Importing…" : "Import from Zed IDE"}
        </Button>
      </div>
    {/if}

    {#if phase === "success"}
      <div class="bg-green-50 dark:bg-green-900/20 p-3 rounded-lg border border-green-200 dark:border-green-800 text-sm text-green-800 dark:text-green-200">
        Connected successfully.
      </div>
    {/if}

    {#if showBrowserUi}
      <div class="flex items-center gap-2 px-3 py-2 border border-border rounded-lg bg-sidebar/50">
        <span class="material-symbols-outlined text-base text-primary animate-spin">
          progress_activity
        </span>
        <span class="text-sm">Waiting for popup authorization…</span>
      </div>

      <div class="flex items-center gap-3 my-1">
        <div class="flex-1 h-px bg-border"></div>
        <span class="text-xs text-text-muted uppercase tracking-wider">
          Or paste callback URL manually
        </span>
        <div class="flex-1 h-px bg-border"></div>
      </div>

      <div class="space-y-4">
        <div>
          <p class="text-sm font-medium mb-2">Step 1: Open this URL in your browser</p>
          <div class="flex gap-2">
            <Input
              value={authData?.authUrl || ""}
              readOnly
              className="flex-1 font-mono text-xs"
            />
            <Button
              variant="secondary"
              icon={clip.copied === "auth_url" ? "check" : "content_copy"}
              onClick={() => clip.copy(authData?.authUrl, "auth_url")}
              disabled={!authData?.authUrl}
            >
              Copy
            </Button>
          </div>
        </div>

        <div>
          <p class="text-sm font-medium mb-2">Step 2: Paste the callback URL here</p>
          <p class="text-xs text-text-muted mb-2">
            After authorization, copy the full URL from your browser (or the local callback page).
          </p>
          <Input
            value={callbackUrl}
            onChange={(e) => (callbackUrl = e.target.value)}
            placeholder="http://127.0.0.1:.../?user_id=...&access_token=..."
            className="font-mono text-xs"
          />
        </div>
      </div>

      {#if error}
        <div class="bg-red-50 dark:bg-red-900/20 p-3 rounded-lg border border-red-200 dark:border-red-800">
          <p class="text-sm text-red-600 dark:text-red-400">{error}</p>
        </div>
      {/if}

      <div class="flex gap-2">
        <Button
          onClick={handleManualCallback}
          fullWidth
          disabled={busy || !callbackUrl.trim() || !authData}
        >
          {busy ? "Connecting…" : "Connect"}
        </Button>
        <Button onClick={handleClose} variant="ghost" fullWidth>
          Cancel
        </Button>
      </div>
    {/if}
  </div>
</Modal>
