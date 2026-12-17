<script>
  import { onMount, untrack } from "svelte";
  import { Modal, Button, Input } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  // Providers using the dynamic-port local callback proxy.
  // Browser OAuth: popup → auto callback → auto exchange → poll-status.
  const PROXY_OAUTH_PROVIDERS = new Set(["trae", "windsurf", "zed", "google-ai-plan"]);

  // Providers offering a paste-token fallback (import-token flow).
  // UX warns if the IDE (which issues the token) is not installed.
  const PASTE_TOKEN_PROVIDERS = {
    trae: {
      label: "Cloud-IDE-JWT",
      instructions:
        "Sign in at trae.ai (or solo.trae.ai), open DevTools → Network, copy the Cloud-IDE-JWT token from any request's Authorization header (~14-day lifetime).",
      placeholder: "Paste Cloud-IDE-JWT here...",
      ideName: "Trae",
      ideOptional: true, // token can be grabbed from DevTools without the IDE
    },
    windsurf: {
      label: "Windsurf API key",
      instructions:
        "In the Windsurf/VS Code IDE, run the \"Windsurf: Provide Auth Token\" command, then copy the displayed sk-ws-... key.",
      placeholder: "Paste sk-ws-... key here...",
      ideName: "Windsurf",
      ideOptional: false,
    },
  };

  /**
   * OAuth Modal Component
   * - Localhost: Auto callback via popup message
   * - Remote: Manual paste callback URL
   */
  let {
    isOpen = false,
    provider = undefined,
    providerInfo = undefined,
    onSuccess = undefined,
    onClose = undefined,
    oauthMeta = undefined,
    idcConfig = undefined,
    reconnectConnectionId = undefined,
  } = $props();

  let step = $state("waiting"); // waiting | input | success | error
  let authData = $state(null);
  let callbackUrl = $state("");
  let error = $state(null);
  let isDeviceCode = $state(false);
  let deviceData = $state(null);
  let polling = $state(false);
  // trae/windsurf: choose between browser OAuth (proxy) and paste-token (import)
  let authMode = $state("browser"); // "browser" | "paste-token"
  let pasteToken = $state("");
  let ideStatus = $state(null);
  let popupRef = null;
  let pollingAbortRef = false;
  let openedRef = false;
  // Proxy-flow session ledger: which provider's proxy THIS modal session
  // started, and whether its stop was already sent. Every stop-proxy call is
  // gated on this — parent re-renders can never spam it, and a close stops
  // the owned proxy exactly once.
  let flowRef = { proxyStarted: false, proxyProvider: null, stopSent: false };
  const clip = useCopyToClipboard();

  // State for client-only values to avoid hydration mismatch
  let isLocalhost = $state(false);
  let placeholderUrl = $state("/callback?code=...");
  let callbackProcessedRef = false;

  // Detect if running on localhost (client-side only)
  onMount(() => {
    if (typeof window !== "undefined") {
      isLocalhost =
        window.location.hostname === "localhost" || window.location.hostname === "127.0.0.1";
      placeholderUrl = `${window.location.origin}/callback?code=...`;
    }
  });

  // Exchange tokens
  const exchangeTokens = async (code, state) => {
    if (!authData) return;
    try {
      const res = await fetch(`/api/oauth/${provider}/exchange`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          code,
          redirectUri: authData.redirectUri,
          codeVerifier: authData.codeVerifier,
          state,
          // Zed: thread the login attempt's system_id so the stored
          // connection keeps the id sent to zed.dev (see register-session).
          ...(authData.systemId ? { systemId: authData.systemId } : {}),
          ...(oauthMeta ? { meta: oauthMeta } : {}),
          ...(reconnectConnectionId ? { reconnectConnectionId } : {}),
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

  const completeXaiManualCode = async (code) => {
    if (!authData?.state) return;
    try {
      const res = await fetch("/api/oauth/xai/manual-code", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code, state: authData.state }),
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

  // Poll for device code token
  const startPolling = async (deviceCode, codeVerifier, interval, extraData, deadlineMs) => {
    pollingAbortRef = false;
    polling = true;
    // Honor the upstream's expires_in when supplied (qoder sets 300s) so we
    // don't time out earlier than the device code itself. Default 120s
    // matches the prior behavior for providers that don't surface a value.
    const startedAt = Date.now();
    const deadline = startedAt + (Number.isFinite(deadlineMs) && deadlineMs > 0 ? deadlineMs : 120_000);

    while (Date.now() < deadline) {
      // Check if polling should be aborted
      if (pollingAbortRef) {
        console.log("[OAuthModal] Polling aborted");
        polling = false;
        return;
      }

      await new Promise((r) => setTimeout(r, interval * 1000));

      // Check again after sleep
      if (pollingAbortRef) {
        console.log("[OAuthModal] Polling aborted after sleep");
        polling = false;
        return;
      }

      try {
        const res = await fetch(`/api/oauth/${provider}/poll`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            deviceCode,
            codeVerifier,
            extraData,
            ...(reconnectConnectionId ? { reconnectConnectionId } : {}),
          }),
        });

        const data = await res.json();

        if (data.success) {
          pollingAbortRef = true; // Stop polling immediately
          step = "success";
          polling = false;
          onSuccess?.();
          return;
        }

        if (data.error === "expired_token" || data.error === "access_denied" || data.fatal) {
          throw new Error(data.errorDescription || data.error);
        }

        if (data.error === "slow_down") {
          interval = Math.min(interval + 5, 30);
        }
      } catch (err) {
        error = err.message;
        step = "error";
        polling = false;
        return;
      }
    }

    error = "Authorization timeout";
    step = "error";
    polling = false;
  };

  // Stop the proxy owned by THIS modal session, at most once. Re-renders,
  // repeated closes, and post-completion calls are all no-ops by construction.
  const stopOwnedProxy = () => {
    const flow = flowRef;
    if (flow.proxyStarted && !flow.stopSent && flow.proxyProvider) {
      flow.stopSent = true;
      fetch(`/api/oauth/${flow.proxyProvider}/stop-proxy`).catch(() => {});
    }
  };

  // Trae/Windsurf/Zed proxy OAuth flow: dynamic-port local callback → auto exchange.
  const startProxyFlow = async (providerId) => {
    // 1. Start the local callback server (returns a dynamic port + callback URL).
    const startRes = await fetch(`/api/oauth/${providerId}/start-proxy`);
    const startData = await startRes.json();
    if (!startRes.ok || !startData.success || !startData.callbackUrl) {
      throw new Error(startData.reason || startData.error || `Failed to start ${providerId} callback server`);
    }
    // Take ownership immediately so a close during the remaining flight still
    // cleans this proxy up (via the close effect or the abort below).
    flowRef.proxyStarted = true;
    flowRef.proxyProvider = providerId;
    flowRef.stopSent = false;
    if (!isOpen) {
      stopOwnedProxy();
      return;
    }
    // 2. Build the authorize URL with redirect_uri = proxy callback URL.
    const authorizeUrl = new URL(`/api/oauth/${providerId}/authorize`, window.location.origin);
    authorizeUrl.searchParams.set("redirect_uri", startData.callbackUrl);
    // Reconnect replaces an existing grant and needs a fresh refresh token.
    if (reconnectConnectionId) authorizeUrl.searchParams.set("force_consent", "1");
    const authRes = await fetch(authorizeUrl);
    const fetchedAuthData = await authRes.json();
    if (!authRes.ok) {
      stopOwnedProxy();
      throw new Error(fetchedAuthData.error);
    }
    if (!isOpen) {
      stopOwnedProxy();
      return;
    }
    // 3. Register the session so the proxy can match the incoming callback.
    //    Zed also passes code_verifier (encodes the RSA private key for decrypt)
    //    + systemId; sent via POST body so secrets never land in URL/query logs.
    const regBody = { state: fetchedAuthData.state };
    if (fetchedAuthData.codeVerifier) regBody.codeVerifier = fetchedAuthData.codeVerifier;
    if (fetchedAuthData.systemId) regBody.systemId = fetchedAuthData.systemId;
    // The loopback proxy exchanges server-side, so it needs the exact redirect
    // URI and (for re-login) the connection to update in place.
    if (fetchedAuthData.redirectUri) regBody.redirectUri = fetchedAuthData.redirectUri;
    if (reconnectConnectionId) regBody.reconnectConnectionId = reconnectConnectionId;
    const regRes = await fetch(`/api/oauth/${providerId}/register-session`, {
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
      throw new Error(regData?.error || "Failed to register login session; please retry");
    }
    if (!isOpen) return; // closed mid-flight: close effect owns cleanup now
    // 4. Open popup; proxy auto-exchanges on callback, modal polls poll-status.
    authData = { ...fetchedAuthData, proxyProvider: providerId };
    step = "waiting";
    popupRef = window.open(fetchedAuthData.authUrl, "oauth_popup", "width=600,height=700");
    if (!popupRef) step = "input"; // popup blocked → fall back to manual paste
  };

  // Start OAuth flow
  const startOAuthFlow = async () => {
    if (!provider) return;
    try {
      error = null;

      // Trae/Windsurf: proxy OAuth (browser mode) — handled by dedicated flow.
      // Paste-token mode is handled by handleManualSubmit (no /authorize call).
      if (PROXY_OAUTH_PROVIDERS.has(provider) && authMode === "browser") {
        await startProxyFlow(provider);
        return;
      }

      // Device code flow providers (must match oauth providers with flowType: "device_code")
      const deviceCodeProviders = [
        "github",
        "kiro",
        "kimi",
        "kimi-coding",
        "kilocode",
        "codebuddy-cn",
        "codebuddy-intl",
        "qoder",
        "qoder-cn",
        "grok-cli",
        "muse",
        "glm",
        "minimax-code",
        "minimax-code-global",
        "nous",
        "opencode-go",
        "opencode-zen",
        "opendesign-go",
      ];
      if (deviceCodeProviders.includes(provider)) {
        isDeviceCode = true;
        step = "waiting";

        const deviceCodeUrl = new URL(`/api/oauth/${provider}/device-code`, window.location.origin);
        if (provider === "kiro" && idcConfig?.startUrl) {
          deviceCodeUrl.searchParams.set("start_url", idcConfig.startUrl);
          if (idcConfig.region) {
            deviceCodeUrl.searchParams.set("region", idcConfig.region);
          }
          deviceCodeUrl.searchParams.set("auth_method", "idc");
        }
        const res = await fetch(deviceCodeUrl.toString());
        const data = await res.json();
        if (!res.ok) throw new Error(data.error);

        deviceData = data;

        // Auto-open verification URL in new tab
        const verifyUrl = data.verification_uri_complete || data.verification_uri;
        if (verifyUrl) window.open(verifyUrl, "_blank", "noopener,noreferrer");

        // Pass extraData for Kiro (contains _clientId, _clientSecret) and
        // Qoder (contains _qoderMachineId / _qoderNonce — needed so mapTokens
        // can persist the machine id alongside the token).
        const extraData = provider === "kiro"
          ? {
              _clientId: data._clientId,
              _clientSecret: data._clientSecret,
              _region: data._region,
              _authMethod: data._authMethod,
              _startUrl: data._startUrl,
            }
          : (provider === "qoder" || provider === "qoder-cn")
          ? {
              _qoderNonce: data._qoderNonce,
              _qoderMachineId: data._qoderMachineId,
              _qoderVerifier: data.codeVerifier,
            }
          : (provider === "kimi" || provider === "kimi-coding")
          ? { _kimiDeviceId: data._kimiDeviceId }
          : provider === "glm"
          ? { _zcodePollToken: data._zcodePollToken }
          : (provider === "minimax-code" || provider === "minimax-code-global")
          ? { _minimaxPollByUser: data._minimaxPollByUser }
          : provider === "opendesign-go"
          ? { _deviceSecret: data._deviceSecret }
          : null;
        startPolling(
          // MiniMax's device-code variant returns no device_code: the token
          // endpoint is polled with the user_code itself.
          data.device_code || data.user_code,
          data.codeVerifier,
          data.interval || 5,
          extraData,
          // Use the upstream's expires_in if present so we don't time out
          // before the device code itself (qoder gives 300s).
          Number.isFinite(data.expires_in) && data.expires_in > 0
            ? data.expires_in * 1000
            : undefined,
        );
        return;
      }

      // Authorization code flow - build redirect URI (some providers require fixed ports)
      const appPort = window.location.port || (window.location.protocol === "https:" ? "443" : "80");
      let redirectUri;
      if (provider === "codex") {
        redirectUri = "http://localhost:1455/auth/callback";
      } else if (provider === "chatgpt") {
        redirectUri = "http://127.0.0.1:1456/auth/callback";
      } else if (provider === "xai") {
        redirectUri = "http://127.0.0.1:56121/callback";
      } else {
        redirectUri = `http://localhost:${appPort}/callback`;
      }

      // Build authorize URL first to get codeVerifier/state for codex server-side mode
      const authorizeUrl = new URL(`/api/oauth/${provider}/authorize`, window.location.origin);
      authorizeUrl.searchParams.set("redirect_uri", redirectUri);
      if (oauthMeta) {
        Object.entries(oauthMeta).forEach(([k, v]) => { if (v) authorizeUrl.searchParams.set(k, v); });
      }
      const res = await fetch(authorizeUrl.toString());
      const data = await res.json();
      if (!res.ok) throw new Error(data.error);

      // Codex: start proxy with server-side session (auto-exchange) + fallback to channels
      let codexProxyActive = false;
      let codexServerSide = false;
      if (provider === "codex") {
        try {
          const proxyUrl = new URL(`/api/oauth/codex/start-proxy`, window.location.origin);
          proxyUrl.searchParams.set("app_port", appPort);
          proxyUrl.searchParams.set("state", data.state);
          proxyUrl.searchParams.set("code_verifier", data.codeVerifier);
          proxyUrl.searchParams.set("redirect_uri", redirectUri);
          const proxyRes = await fetch(proxyUrl.toString());
          const proxyData = await proxyRes.json();
          codexProxyActive = proxyData.success;
          codexServerSide = !!proxyData.serverSide;
        } catch {
          codexProxyActive = false;
        }
      }

      // xAI: same fixed-port server-side proxy pattern as codex (port 56121)
      let xaiProxyActive = false;
      let xaiServerSide = false;
      if (provider === "xai") {
        try {
          const proxyUrl = new URL(`/api/oauth/xai/start-proxy`, window.location.origin);
          proxyUrl.searchParams.set("app_port", appPort);
          proxyUrl.searchParams.set("state", data.state);
          proxyUrl.searchParams.set("code_verifier", data.codeVerifier);
          proxyUrl.searchParams.set("redirect_uri", redirectUri);
          const proxyRes = await fetch(proxyUrl.toString());
          const proxyData = await proxyRes.json();
          xaiProxyActive = proxyData.success;
          xaiServerSide = !!proxyData.serverSide;
          if (!xaiProxyActive && proxyData.reason === "port_busy") {
            throw new Error("Port 56121 in use; close the conflicting process and retry");
          }
        } catch (e) {
          if (e?.message) throw e;
          xaiProxyActive = false;
        }
      }

      // ChatGPT: fixed-port loopback proxy (port 1456). The token exchange needs
      // the client_id ChatGPT issues on the redirect, so the proxy completes it.
      let chatgptServerSide = false;
      if (provider === "chatgpt") {
        try {
          const proxyUrl = new URL(`/api/oauth/chatgpt/start-proxy`, window.location.origin);
          proxyUrl.searchParams.set("state", data.state);
          proxyUrl.searchParams.set("code_verifier", data.codeVerifier);
          proxyUrl.searchParams.set("redirect_uri", redirectUri);
          proxyUrl.searchParams.set("nonce", data.nonce || "");
          if (reconnectConnectionId) proxyUrl.searchParams.set("reconnect_connection_id", reconnectConnectionId);
          const proxyRes = await fetch(proxyUrl.toString());
          const proxyData = await proxyRes.json();
          chatgptServerSide = !!proxyData.serverSide;
          if (!chatgptServerSide) {
            // A listener without a registered session can never complete; free the port.
            fetch("/api/oauth/chatgpt/stop-proxy").catch(() => {});
          }
          if (!proxyData.success) {
            throw new Error(
              proxyData.reason === "port_busy"
                ? "Port 1456 in use; close the conflicting process and retry"
                : proxyData.reason || "Could not start the ChatGPT callback server"
            );
          }
        } catch (e) {
          if (e?.message) throw e;
        }
      }

      authData = { ...data, redirectUri, codexServerSide, xaiServerSide, chatgptServerSide };

      // Take ownership of server-side proxies so close stops them exactly once
      // (replaces the per-provider stop branches; same behavior, one ledger).
      if ((provider === "codex" && codexProxyActive) || (provider === "xai" && xaiProxyActive) || (provider === "chatgpt" && chatgptServerSide)) {
        flowRef.proxyStarted = true;
        flowRef.proxyProvider = provider;
        flowRef.stopSent = false;
      }

      // Guard: device_code providers return authUrl:null from /authorize. Never window.open(null)
      // (browsers coerce it to the relative path ".../null").
      if (!data.authUrl) {
        if (data.flowType === "device_code") {
          throw new Error(
            `Provider ${provider} uses device-code login but is not wired in the OAuth modal device-code list`
          );
        }
        throw new Error("No authorization URL returned from OAuth provider");
      }

      if (provider === "codex" && codexProxyActive) {
        // Proxy active: callback will be handled server-side (auto-exchange) or via channels (fallback)
        step = "waiting";
        popupRef = window.open(data.authUrl, "oauth_popup", "width=600,height=700");
        if (!popupRef) {
          step = "input";
        }
      } else if (provider === "xai" && xaiProxyActive) {
        step = "waiting";
        popupRef = window.open(data.authUrl, "oauth_popup", "width=600,height=700");
        if (!popupRef) {
          step = "input";
        }
      } else if (provider === "chatgpt" && chatgptServerSide) {
        step = "waiting";
        popupRef = window.open(data.authUrl, "oauth_popup", "width=600,height=700");
        if (!popupRef) {
          step = "input";
        }
      } else if (!isLocalhost || provider === "codex" || provider === "xai" || provider === "chatgpt") {
        // Non-localhost or proxy failed: manual input mode
        step = "input";
        window.open(data.authUrl, "_blank");
      } else {
        // Localhost (non-Codex/xAI): Open popup and wait for message
        step = "waiting";
        popupRef = window.open(data.authUrl, "oauth_popup", "width=600,height=700");
        if (!popupRef) {
          step = "input";
        }
      }
    } catch (err) {
      error = err.message;
      step = "error";
    }
  };

  // Reset state and start OAuth when modal opens — exactly once per open.
  // Guarded by openedRef so StrictMode/effect re-runs never open extra tabs.
  $effect(() => {
    const open = isOpen;
    const prov = provider;
    if (!open || !prov) return;
    untrack(() => {
      if (openedRef) return;
      openedRef = true;
      authData = null;
      callbackUrl = "";
      error = null;
      isDeviceCode = false;
      deviceData = null;
      polling = false;
      authMode = "browser";
      pasteToken = "";
      ideStatus = null;
      pollingAbortRef = false;
      flowRef = { proxyStarted: false, proxyProvider: null, stopSent: false };
      // Best-effort IDE detection for paste-token providers (Trae/Windsurf)
      if (PASTE_TOKEN_PROVIDERS[prov]) {
        fetch(`/api/oauth/${prov}/ide-status`)
          .then((r) => r.json())
          .then((data) => { ideStatus = data; })
          .catch(() => { ideStatus = { installed: false, path: null }; });
      }
      startOAuthFlow();
    });
  });

  // Cleanup when the modal closes: abort polling and stop the proxy THIS
  // session started, exactly once. Deps are stable primitives, so unrelated
  // parent re-renders cannot reach the stop call (previously every parent
  // render re-fired stop-proxy while the modal was closed).
  $effect(() => {
    const open = isOpen;
    const _prov = provider;
    if (open) return;
    untrack(() => {
      pollingAbortRef = true;
      openedRef = false;
      stopOwnedProxy();
      flowRef = { proxyStarted: false, proxyProvider: null, stopSent: false };
    });
  });

  // Server-side proxy mode (codex/xai fixed-port + trae/windsurf dynamic-port):
  // poll status until the proxy auto-exchanges and saves the connection.
  $effect(() => {
    const currentAuthData = authData;
    const pollProvider = currentAuthData?.codexServerSide
      ? "codex"
      : currentAuthData?.xaiServerSide
        ? "xai"
        : currentAuthData?.chatgptServerSide
          ? "chatgpt"
          : currentAuthData?.proxyProvider
            ? currentAuthData.proxyProvider
            : null;
    if (!pollProvider || !currentAuthData?.state) return;
    if (callbackProcessedRef) return;
    let cancelled = false;
    const POLL_INTERVAL_MS = 1500;
    // Google's consent/plan-upgrade screen can run past 5 minutes; its proxy
    // keeps the listener for 10, so poll at least that long.
    const MAX_ATTEMPTS = pollProvider === "google-ai-plan" ? 400 : 200;
    let attempts = 0;

    const tick = async () => {
      if (cancelled || callbackProcessedRef) return;
      attempts += 1;
      try {
        const res = await fetch(`/api/oauth/${pollProvider}/poll-status?state=${encodeURIComponent(currentAuthData.state)}`);
        const data = await res.json();
        if (cancelled || callbackProcessedRef) return;
        if (data.status === "done") {
          callbackProcessedRef = true;
          step = "success";
          onSuccess?.();
          return;
        }
        if (data.status === "error") {
          callbackProcessedRef = true;
          error = data.error || "Authentication failed";
          step = "error";
          return;
        }
      } catch {
        // Network error, keep polling
      }
      if (attempts >= MAX_ATTEMPTS) {
        callbackProcessedRef = true;
        error = "Authentication timeout";
        step = "error";
        return;
      }
      setTimeout(tick, POLL_INTERVAL_MS);
    };
    setTimeout(tick, POLL_INTERVAL_MS);
    return () => { cancelled = true; };
  });

  // Listen for OAuth callback via multiple methods
  $effect(() => {
    const currentAuthData = authData;
    const _prov = provider;
    const _meta = oauthMeta;
    const _reconnect = reconnectConnectionId;
    if (!currentAuthData) return;

    return untrack(() => {
      callbackProcessedRef = false; // Reset when authData changes

      // Handler for callback data - only process once
      const handleCallback = async (data) => {
        if (callbackProcessedRef) return; // Already processed

        const { code, token, state, error: callbackError, errorDescription } = data;

        if (callbackError) {
          callbackProcessedRef = true;
          error = errorDescription || callbackError;
          step = "error";
          return;
        }

        if (token || code) {
          callbackProcessedRef = true;
          await exchangeTokens(token || code, state);
        }
      };

      // Method 1: postMessage from popup
      const handleMessage = (event) => {
        // Allow messages from same origin or localhost (any port)
        const isLocalhostOrigin = event.origin.includes("localhost") || event.origin.includes("127.0.0.1");
        const isSameOrigin = event.origin === window.location.origin;
        if (!isLocalhostOrigin && !isSameOrigin) return;

        if (event.data?.type === "oauth_callback") {
          handleCallback(event.data.data);
        }
      };
      window.addEventListener("message", handleMessage);

      // Method 2: BroadcastChannel
      let channel;
      try {
        channel = new BroadcastChannel("oauth_callback");
        channel.onmessage = (event) => handleCallback(event.data);
      } catch (e) {
        console.log("BroadcastChannel not supported");
      }

      // Method 3: localStorage event
      const handleStorage = (event) => {
        if (event.key === "oauth_callback" && event.newValue) {
          try {
            const data = JSON.parse(event.newValue);
            handleCallback(data);
            localStorage.removeItem("oauth_callback");
          } catch (e) {
            console.log("Failed to parse localStorage data");
          }
        }
      };
      window.addEventListener("storage", handleStorage);

      // Also check localStorage on mount (in case callback already happened)
      try {
        const stored = localStorage.getItem("oauth_callback");
        if (stored) {
          const data = JSON.parse(stored);
          if (data.timestamp && Date.now() - data.timestamp < 30000) {
            handleCallback(data);
          }
          localStorage.removeItem("oauth_callback");
        }
      } catch {
        // localStorage may be unavailable or data may be malformed - ignore silently
      }

      return () => {
        window.removeEventListener("message", handleMessage);
        window.removeEventListener("storage", handleStorage);
        if (channel) channel.close();
      };
    });
  });

  // Handle manual URL input
  const handleManualSubmit = async () => {
    try {
      error = null;

      // Paste-token mode (Trae/Windsurf): token goes straight to /exchange
      if (authMode === "paste-token" && PASTE_TOKEN_PROVIDERS[provider]) {
        const token = pasteToken.trim();
        if (!token) throw new Error("Missing token");
        const res = await fetch(`/api/oauth/${provider}/exchange`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ code: token }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error);
        step = "success";
        onSuccess?.();
        return;
      }

      const input = callbackUrl.trim();

      // ChatGPT (SIWC): the callback carries the issued client_id the token
      // exchange must reuse; the server-side proxy normally consumes this.
      if (provider === "chatgpt" && input.includes("://")) {
        const callback = new URL(input);
        const callbackError = callback.searchParams.get("error");
        if (callbackError) {
          throw new Error(callback.searchParams.get("error_description") || callbackError);
        }
        const code = callback.searchParams.get("code") || "";
        if (!code) throw new Error("No authorization code found in URL");
        const res = await fetch("/api/oauth/chatgpt/exchange", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            code,
            state: callback.searchParams.get("state") || authData?.state,
            redirectUri: authData?.redirectUri,
            codeVerifier: authData?.codeVerifier,
            meta: {
              clientId: callback.searchParams.get("client_id") || undefined,
              nonce: authData?.nonce,
            },
            ...(reconnectConnectionId ? { reconnectConnectionId } : {}),
          }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error);
        step = "success";
        onSuccess?.();
        return;
      }

      // Trae/Windsurf/Zed proxy flow fallback (popup blocked): paste the full callback URL
      if (PROXY_OAUTH_PROVIDERS.has(provider) && input) {
        let manualCode = input;
        let manualState = authData?.state;
        // Google's loopback URL carries a plain code (not a provider-specific
        // payload), so pull it out instead of forwarding the whole URL.
        if (provider === "google-ai-plan" && input.includes("://")) {
          const callback = new URL(input);
          const callbackError = callback.searchParams.get("error");
          if (callbackError) {
            throw new Error(callback.searchParams.get("error_description") || callbackError);
          }
          manualCode = callback.searchParams.get("code") || "";
          manualState = callback.searchParams.get("state") || manualState;
          if (!manualCode) throw new Error("No authorization code found in URL");
        }
        const res = await fetch(`/api/oauth/${provider}/exchange`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            code: manualCode,
            state: manualState,
            // Zed manual fallback needs the same attempt material as the
            // automatic path (redirectUri + RSA verifier + system_id).
            ...(authData?.redirectUri ? { redirectUri: authData.redirectUri } : {}),
            ...(authData?.codeVerifier ? { codeVerifier: authData.codeVerifier } : {}),
            ...(authData?.systemId ? { systemId: authData.systemId } : {}),
            ...(reconnectConnectionId ? { reconnectConnectionId } : {}),
          }),
        });
        const data = await res.json();
        if (!res.ok) throw new Error(data.error);
        step = "success";
        onSuccess?.();
        return;
      }

      // Detect raw JWT access token (starts with eyJ) — skip URL parsing
      if (input.startsWith("eyJ") && input.includes(".")) {
        await exchangeTokens(input, null);
        return;
      }

      if (provider === "xai" && input && !input.includes("://") && !input.includes("?") && !input.includes("code=")) {
        await completeXaiManualCode(input);
        return;
      }

      if (provider === "kimchi" && input && !input.includes("://") && !input.includes("?")) {
        await exchangeTokens(input, null);
        return;
      }

      const url = new URL(input);
      const code = url.searchParams.get("code");
      const token = url.searchParams.get("token");
      const state = url.searchParams.get("state");
      const errorParam = url.searchParams.get("error");

      if (errorParam) {
        throw new Error(url.searchParams.get("error_description") || errorParam);
      }

      if (!code && !token) {
        throw new Error(
          provider === "xai"
            ? "Paste the callback URL or copied xAI code"
            : provider === "kimchi"
              ? "No Kimchi token found in URL"
              : "No authorization code found in URL"
        );
      }

      await exchangeTokens(token || code, state);
    } catch (err) {
      error = err.message;
      step = "error";
    }
  };

  // Clear session on modal close + cleanup proxy (idempotent: the owned
  // proxy is stopped at most once across effect-close, button-close, and
  // Escape/backdrop-close — all funnel through here or the close effect).
  const handleClose = () => {
    stopOwnedProxy();
    onClose?.();
  };

  const isXaiProvider = $derived(provider === "xai");
  const isKimchiProvider = $derived(provider === "kimchi");
  const deviceLoginUrl = $derived(deviceData?.verification_uri_complete || deviceData?.verification_uri || "");
  const modalTitle = $derived(
    reconnectConnectionId
      ? `Reconnect ${providerInfo?.name}`
      : isXaiProvider
        ? "Connect Grok Build OAuth"
        : `Connect ${providerInfo?.name}`
  );
  const manualPlaceholder = $derived(
    isXaiProvider
      ? "http://127.0.0.1:56121/callback?code=... or copied code"
      : isKimchiProvider
        ? `${placeholderUrl.replace("code=...", "token=...")} or copied token`
        : placeholderUrl
  );
</script>

{#if provider && providerInfo}
  <Modal {isOpen} title={modalTitle} onClose={handleClose} size="lg">
    <div class="flex flex-col gap-4">
      <!-- Proxy OAuth (trae/windsurf/zed): browser flow; paste-token only when configured -->
      {#if PROXY_OAUTH_PROVIDERS.has(provider) && (step === "waiting" || step === "input" || step === "error")}
        {#if PASTE_TOKEN_PROVIDERS[provider]}
          <div class="flex gap-2">
            <button
              type="button"
              onclick={() => { authMode = "browser"; error = null; step = "waiting"; startOAuthFlow(); }}
              class={`flex-1 rounded-lg border px-3 py-2 text-sm transition-colors ${authMode === "browser" ? "border-primary bg-primary/10 text-primary" : "border-border text-text-muted hover:text-primary"}`}
            >
              🌐 Sign in with browser
            </button>
            <button
              type="button"
              onclick={() => { authMode = "paste-token"; error = null; step = "input"; }}
              class={`flex-1 rounded-lg border px-3 py-2 text-sm transition-colors ${authMode === "paste-token" ? "border-primary bg-primary/10 text-primary" : "border-border text-text-muted hover:text-primary"}`}
            >
              🔑 Paste token
            </button>
          </div>
        {/if}

        {#if authMode === "browser"}
          {#if step === "waiting"}
            <div class="flex items-center gap-2 px-3 py-2 border border-border rounded-lg bg-sidebar/50">
              <span class="material-symbols-outlined text-base text-primary animate-spin">progress_activity</span>
              <span class="text-sm">Waiting for browser authorization…</span>
            </div>
          {/if}
          {#if step === "input"}
            <div class="space-y-3">
              <p class="text-sm text-text-muted">
                Popup was blocked. After authorizing in the browser, paste the full callback URL here:
              </p>
              <Input
                value={callbackUrl}
                oninput={(e) => (callbackUrl = e.target.value)}
                placeholder="http://127.0.0.1:.../callback?..."
                class="font-mono text-xs"
              />
              <div class="flex gap-2">
                <Button onclick={handleManualSubmit} fullWidth disabled={!callbackUrl}>Connect</Button>
                <Button onclick={handleClose} variant="ghost" fullWidth>Cancel</Button>
              </div>
            </div>
          {/if}
        {/if}

        {#if authMode === "paste-token" && PASTE_TOKEN_PROVIDERS[provider]}
          <div class="space-y-3">
            {#if ideStatus && !ideStatus.installed}
              <div class={`px-3 py-2 rounded-lg text-sm ${PASTE_TOKEN_PROVIDERS[provider].ideOptional ? "bg-blue-500/10 text-blue-700 dark:text-blue-300" : "bg-yellow-500/10 text-yellow-600 dark:text-yellow-300"}`}>
                {PASTE_TOKEN_PROVIDERS[provider].ideName} IDE not detected.{PASTE_TOKEN_PROVIDERS[provider].ideOptional
                  ? " You can still grab the token from DevTools."
                  : ` Install ${PASTE_TOKEN_PROVIDERS[provider].ideName} IDE to get the token, or use "Sign in with browser".`}
              </div>
            {/if}
            <p class="text-sm text-text-muted">{PASTE_TOKEN_PROVIDERS[provider].instructions}</p>
            <Input
              value={pasteToken}
              oninput={(e) => (pasteToken = e.target.value)}
              placeholder={PASTE_TOKEN_PROVIDERS[provider].placeholder}
              class="font-mono text-xs"
            />
            <div class="flex gap-2">
              <Button onclick={handleManualSubmit} fullWidth disabled={!pasteToken}>Connect</Button>
              <Button onclick={handleClose} variant="ghost" fullWidth>Cancel</Button>
            </div>
          </div>
        {/if}
      {/if}

      <!-- Waiting + Manual Input combined (non-device-code, non-proxy) -->
      {#if (step === "waiting" || step === "input") && !isDeviceCode && !PROXY_OAUTH_PROVIDERS.has(provider)}
        <!-- Option A: Auto via popup -->
        <div class="flex items-center gap-2 px-3 py-2 border border-border rounded-lg bg-sidebar/50">
          <span class="material-symbols-outlined text-base text-primary animate-spin">
            progress_activity
          </span>
          <span class="text-sm">
            {isXaiProvider ? "Waiting for Grok Build OAuth…" : "Waiting for popup authorization…"}
          </span>
        </div>

        <!-- Divider -->
        <div class="flex items-center gap-3 my-1">
          <div class="flex-1 h-px bg-border"></div>
          <span class="text-xs text-text-muted uppercase tracking-wider">Or paste callback URL manually</span>
          <div class="flex-1 h-px bg-border"></div>
        </div>

        <!-- Option B: Manual paste -->
        <div class="space-y-4">
          <div>
            <p class="text-sm font-medium mb-2">
              Step 1: Open this {isXaiProvider ? "Grok Build OAuth URL" : "URL"} in your browser
            </p>
            <div class="flex gap-2">
              <Input value={authData?.authUrl || ""} readonly class="flex-1 font-mono text-xs" />
              <Button variant="secondary" icon={clip.copied === "auth_url" ? "check" : "content_copy"} onclick={() => clip.copy(authData?.authUrl, "auth_url")} disabled={!authData?.authUrl}>
                Copy
              </Button>
            </div>
          </div>

          <div>
            <p class="text-sm font-medium mb-2">
              Step 2: Paste the {provider === "xai" ? "callback URL or copied code" : isKimchiProvider ? "callback URL or copied token" : "callback URL"} here
            </p>
            <p class="text-xs text-text-muted mb-2">
              {provider === "xai"
                ? "If xAI shows a code instead of redirecting, paste that code here."
                : isKimchiProvider
                  ? "After authorization, copy the full callback URL or token from your browser."
                : "After authorization, copy the full URL from your browser."}
            </p>
            <Input
              value={callbackUrl}
              oninput={(e) => (callbackUrl = e.target.value)}
              placeholder={manualPlaceholder}
              class="font-mono text-xs"
            />
          </div>
        </div>

        <div class="flex gap-2">
          <Button onclick={handleManualSubmit} fullWidth disabled={!callbackUrl}>
            Connect
          </Button>
          <Button onclick={handleClose} variant="ghost" fullWidth>
            Cancel
          </Button>
        </div>
      {/if}

      <!-- Device Code Flow - Waiting -->
      {#if step === "waiting" && isDeviceCode && deviceData}
        <div class="text-center py-4">
          <p class="text-sm text-text-muted mb-4">
            Visit the login URL below and authorize:
          </p>
          <div class="bg-sidebar p-4 rounded-lg mb-4">
            <p class="text-xs text-text-muted mb-1">Login URL</p>
            <div class="flex items-center gap-2">
              <code class="flex-1 text-sm break-all">{deviceLoginUrl}</code>
              <Button
                size="sm"
                variant="ghost"
                icon={clip.copied === "login_url" ? "check" : "content_copy"}
                onclick={() => clip.copy(deviceLoginUrl, "login_url")}
                disabled={!deviceLoginUrl}
              />
              <Button
                size="sm"
                variant="ghost"
                icon="open_in_new"
                onclick={() => window.open(deviceLoginUrl, "_blank", "noopener,noreferrer")}
                disabled={!deviceLoginUrl}
              >
                Open
              </Button>
            </div>
          </div>
          {#if deviceData.user_code}
            <div class="bg-primary/10 p-4 rounded-lg">
              <p class="text-xs text-text-muted mb-1">Your Code</p>
              <div class="flex items-center justify-center gap-2">
                <p class="text-2xl font-mono font-bold text-primary">{deviceData.user_code}</p>
                <Button
                  size="sm"
                  variant="ghost"
                  icon={clip.copied === "user_code" ? "check" : "content_copy"}
                  onclick={() => clip.copy(deviceData.user_code, "user_code")}
                />
              </div>
            </div>
          {/if}
        </div>
        {#if polling}
          <div class="flex items-center justify-center gap-2 text-sm text-text-muted">
            <span class="material-symbols-outlined animate-spin">progress_activity</span>
            Waiting for authorization...
          </div>
        {/if}
      {/if}

      <!-- Success Step -->
      {#if step === "success"}
        <div class="text-center py-6">
          <div class="size-16 mx-auto mb-4 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center">
            <span class="material-symbols-outlined text-3xl text-green-600">check_circle</span>
          </div>
          <h3 class="text-lg font-semibold mb-2">Connected Successfully!</h3>
          <p class="text-sm text-text-muted mb-4">
            Your {providerInfo.name} account has been connected.
          </p>
          <Button onclick={handleClose} fullWidth>
            Done
          </Button>
        </div>
      {/if}

      <!-- Error Step -->
      {#if step === "error"}
        <div class="text-center py-6">
          <div class="size-16 mx-auto mb-4 rounded-full bg-red-100 dark:bg-red-900/30 flex items-center justify-center">
            <span class="material-symbols-outlined text-3xl text-red-600">error</span>
          </div>
          <h3 class="text-lg font-semibold mb-2">Connection Failed</h3>
          <p class="text-sm text-red-600 mb-4">{error}</p>
          <div class="flex gap-2">
            <Button onclick={startOAuthFlow} variant="secondary" fullWidth>
              Try Again
            </Button>
            <Button onclick={handleClose} variant="ghost" fullWidth>
              Cancel
            </Button>
          </div>
        </div>
      {/if}
    </div>
  </Modal>
{/if}
