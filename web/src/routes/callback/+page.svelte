<script>
  import { page } from "$app/state";

  let status = $state("processing");

  const searchParams = $derived(page.url.searchParams);

  $effect(() => {
    const code = searchParams.get("code");
    const token = searchParams.get("token");
    const stateParam = searchParams.get("state");
    const error = searchParams.get("error");
    const errorDescription = searchParams.get("error_description");

    const callbackData = {
      code,
      token,
      state: stateParam,
      error,
      errorDescription,
      fullUrl: window.location.href,
    };

    // Trusted origins that may receive this callback. The OAuth code/state
    // must only be relayed to the dashboard window we expect to be the opener
    // (same origin) or the Codex helper that listens on a fixed loopback port.
    // Any other origin is treated as hostile (drive-by attacker that opened
    // the popup against the well-known redirect_uri to phish the code).
    const expectedOrigins = [
      window.location.origin, // Same origin (for most providers)
      "http://localhost:1455", // Codex specific port
    ];

    // Method 1: postMessage to opener (popup mode)
    // Send once per expected origin. The browser delivers the message only
    // when the opener's origin matches the targetOrigin we pass — using "*"
    // here would leak the code/state to any opener (e.g. an attacker page
    // that opened this URL in a popup), so iterate over the allowlist.
    if (window.opener) {
      for (const origin of expectedOrigins) {
        try {
          window.opener.postMessage({ type: "oauth_callback", data: callbackData }, origin);
        } catch (e) {
          console.log("postMessage failed:", e);
        }
      }
    }

    // Method 2: BroadcastChannel (same origin tabs)
    try {
      const channel = new BroadcastChannel("oauth_callback");
      channel.postMessage(callbackData);
      channel.close();
    } catch (e) {
      console.log("BroadcastChannel failed:", e);
    }

    // Method 3: localStorage event (fallback)
    try {
      localStorage.setItem("oauth_callback", JSON.stringify({ ...callbackData, timestamp: Date.now() }));
    } catch (e) {
      console.log("localStorage failed:", e);
    }

    // An error callback settles the flow too: never show "success" for it.
    if (error) {
      setTimeout(() => (status = "error"), 0);
      return;
    }

    if (!(code || token)) {
      setTimeout(() => (status = "manual"), 0);
      return;
    }

    status = "success";
    setTimeout(() => {
      window.close();
      setTimeout(() => (status = "done"), 500);
    }, 1500);
  });
</script>

<div class="min-h-screen flex items-center justify-center bg-bg">
  <div class="text-center p-8 max-w-md">
    {#if status === "processing"}
      <div class="size-16 mx-auto mb-4 rounded-full bg-brand-500/10 flex items-center justify-center">
        <span class="material-symbols-outlined text-3xl text-primary animate-spin">progress_activity</span>
      </div>
      <h1 class="text-xl font-semibold mb-2">Processing...</h1>
      <p class="text-text-muted">Please wait while we complete the authorization.</p>
    {/if}

    {#if status === "success" || status === "done"}
      <div class="size-16 mx-auto mb-4 rounded-full bg-green-100 dark:bg-green-900/30 flex items-center justify-center">
        <span class="material-symbols-outlined text-3xl text-green-600">check_circle</span>
      </div>
      <h1 class="text-xl font-semibold mb-2">Authorization Successful!</h1>
      <p class="text-text-muted">
        {status === "success" ? "This window will close automatically..." : "You can close this tab now."}
      </p>
    {/if}

    {#if status === "error"}
      <div class="size-16 mx-auto mb-4 rounded-full bg-red-100 dark:bg-red-900/30 flex items-center justify-center">
        <span class="material-symbols-outlined text-3xl text-red-600">error</span>
      </div>
      <h1 class="text-xl font-semibold mb-2">Authorization Failed</h1>
      <p class="text-text-muted break-words">
        {searchParams.get("error_description") || searchParams.get("error") || "The authorization was not completed."}
      </p>
    {/if}

    {#if status === "manual"}
      <div class="size-16 mx-auto mb-4 rounded-full bg-yellow-100 dark:bg-yellow-900/30 flex items-center justify-center">
        <span class="material-symbols-outlined text-3xl text-yellow-600">info</span>
      </div>
      <h1 class="text-xl font-semibold mb-2">Copy This URL</h1>
      <p class="text-text-muted mb-4">
        Please copy the URL from the address bar and paste it in the application.
      </p>
      <div class="bg-surface border border-border rounded-lg p-3 text-left">
        <code class="text-xs break-all">{typeof window !== "undefined" ? window.location.href : ""}</code>
      </div>
    {/if}
  </div>
</div>
