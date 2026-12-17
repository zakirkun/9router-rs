<script>
  import { onDestroy } from "svelte";
  import { Modal, Button } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  const CLUSTERS = [
    { id: "cn", flag: "🇨🇳", name: "China (Mainland)", host: "mimo-server-cn" },
    { id: "sgp", flag: "🇸🇬", name: "Singapore", host: "mimo-server-sgp" },
    { id: "ams", flag: "🇪🇺", name: "Europe · Amsterdam", host: "mimo-server-ams" },
    { id: "ru", flag: "🇷🇺", name: "Russia", host: "mimo-server-ru" },
    { id: "in", flag: "🇮🇳", name: "India", host: "mimo-server-in" },
  ];

  let { isOpen = false, onSuccess = undefined, onClose = undefined } = $props();

  let phase = $state("detecting"); // detecting | found | not-found | importing
  let detectResult = $state(null);
  let existingConnection = $state(null);
  let error = $state(null);

  let showClusterModal = $state(false);
  let sessBusy = $state(false);
  let sessPolling = $state(false);
  let sessError = $state(null);
  let sessPageUrl = $state(null);
  let sessRegion = $state("cn");
  let sessTimer = null;

  function stopSessionPoll() {
    if (sessTimer) {
      clearInterval(sessTimer);
      sessTimer = null;
    }
    sessPolling = false;
  }

  onDestroy(() => stopSessionPoll());

  $effect(() => {
    if (!isOpen) return;

    phase = "detecting";
    error = null;
    detectResult = null;
    existingConnection = null;
    showClusterModal = false;
    sessError = null;

    const runDetect = async () => {
      try {
        const res = await fetch("/api/oauth/xiaomi-mimo/auto-import", {
          signal: AbortSignal.timeout(5000),
        });
        const data = await res.json();

        if (data.found && data.apiKey) {
          detectResult = data;
          phase = "found";

          fetch("/api/providers", { signal: AbortSignal.timeout(3000) })
            .then((r) => r.json())
            .then((provData) => {
              const foundConn = (provData.connections || []).find(
                (c) =>
                  c.provider === "xiaomi-mimo" &&
                  data.uid &&
                  (c.email === `${data.uid}@xiaomi` ||
                    c.providerSpecificData?.uid === data.uid ||
                    c.providerSpecificData?.mimoUserId === data.uid)
              );
              if (foundConn) existingConnection = foundConn;
            })
            .catch(() => {});
        } else {
          phase = "not-found";
        }
      } catch {
        phase = "not-found";
      }
    };

    runDetect();
  });

  async function handleImportLocal() {
    if (!detectResult?.apiKey) return;
    phase = "importing";
    error = null;

    try {
      const res = await fetch("/api/oauth/xiaomi-mimo/api-key", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          apiKey: detectResult.apiKey,
          uid: detectResult.uid,
          baseUrl: detectResult.baseUrl,
          mimoPassToken: detectResult.mimoPassToken || null,
          mimoUserId: detectResult.mimoUserId || null,
          mimoCUserId: detectResult.mimoCUserId || null,
        }),
      });
      const data = await res.json();
      if (!res.ok || !data.success) throw new Error(data.error || "Import failed");
      onSuccess?.(data.connection);
      onClose?.();
    } catch (err) {
      phase = "found";
      error = err.message;
    }
  }

  async function startSessionLogin(region) {
    sessBusy = true;
    sessError = null;
    showClusterModal = false;
    sessRegion = region;
    try {
      const res = await fetch("/api/oauth/xiaomi-mimo/login/start", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ region }),
      });
      const data = await res.json();
      if (!res.ok || !data.pageUrl) throw new Error(data.error || "Failed to start login");
      sessPageUrl = data.pageUrl;
      window.open(data.pageUrl, "mimo-session-login", "width=500,height=760");
      sessPolling = true;
      const startedAt = Date.now();
      sessTimer = setInterval(async () => {
        if (Date.now() - startedAt > 14 * 60 * 1000) {
          stopSessionPoll();
          sessError = "Login timed out. Please retry.";
          return;
        }
        try {
          const sres = await fetch(`/api/oauth/xiaomi-mimo/login/status?state=${data.state}`);
          const sd = await sres.json();
          if (sd.status === "pending") return;
          stopSessionPoll();
          if (sd.status !== "done") {
            sessError = sd.error || "Login session expired — please retry.";
            return;
          }
          const save = await fetch("/api/oauth/xiaomi-mimo/api-key", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              apiKey: "",
              uid: sd.userId || null,
              mimoPassToken: sd.passToken,
              mimoUserId: sd.userId || null,
              mimoCUserId: sd.cUserId || null,
              region: sd.region || sessRegion,
            }),
          });
          const saved = await save.json();
          if (!save.ok || !saved.success) throw new Error(saved.error || "Failed to save credentials");
          onSuccess?.(saved.connection);
          onClose?.();
        } catch (err) {
          stopSessionPoll();
          sessError = err.message;
        }
      }, 2500);
    } catch (err) {
      sessError = err.message;
    } finally {
      sessBusy = false;
    }
  }
</script>

{#snippet serverLoginCard()}
  <div class="bg-surface p-3 rounded-lg border border-border flex flex-col gap-2">
    <div class="flex items-center justify-between">
      <div class="flex items-center gap-1.5">
        <span class="material-symbols-outlined text-primary text-base">login</span>
        <span class="text-xs sm:text-sm font-semibold">Browser Login</span>
        <span class="text-[11px] text-text-muted">No Desktop required</span>
      </div>
      <span class="text-[11px] text-text-muted">Weekly quota</span>
    </div>
    {#if sessPolling}
      <div class="flex flex-col gap-1.5">
        <Button variant="outline" size="sm" fullWidth disabled>
          Waiting for login...
        </Button>
        {#if sessPageUrl}
          <Button
            onClick={() => window.open(sessPageUrl, "mimo-session-login", "width=500,height=760")}
            variant="ghost"
            size="sm"
            fullWidth
          >
            Reopen login window
          </Button>
        {/if}
      </div>
    {:else}
      <Button onClick={() => (showClusterModal = true)} variant="outline" size="sm" fullWidth disabled={sessBusy}>
        {sessBusy ? "Starting..." : "Choose cluster & sign in"}
      </Button>
    {/if}
    {#if sessError}
      <p class="text-[11px] text-red-500">{translate(sessError)}</p>
    {/if}
  </div>
{/snippet}

<Modal {isOpen} title={translate("Connect Xiaomi MiMo")} {onClose} size="lg">
  <div class="flex flex-col gap-3.5">
    {#if phase === "detecting"}
      <div class="text-center py-6">
        <div class="size-12 mx-auto mb-3 rounded-full bg-primary/10 flex items-center justify-center">
          <span class="material-symbols-outlined text-2xl text-primary animate-spin">
            progress_activity
          </span>
        </div>
        <p class="text-sm text-text-muted">Reading local MiMo Desktop credentials...</p>
      </div>
    {/if}

    {#if phase === "importing"}
      <div class="text-center py-6">
        <div class="size-12 mx-auto mb-3 rounded-full bg-primary/10 flex items-center justify-center">
          <span class="material-symbols-outlined text-2xl text-primary animate-spin">
            progress_activity
          </span>
        </div>
        <p class="text-sm font-medium">Connecting...</p>
      </div>
    {/if}

    {#if phase === "found" && detectResult}
      <div class="flex flex-col gap-3">
        <div class="flex items-center gap-1.5 text-xs font-semibold text-text-muted px-0.5">
          <span class="material-symbols-outlined text-primary text-sm">desktop_windows</span>
          <span>Desktop Plan · Local credentials</span>
        </div>

        {#if existingConnection}
          <div class="bg-blue-50 dark:bg-blue-900/20 p-3 rounded-lg border border-blue-200 dark:border-blue-800">
            <div class="flex gap-2.5 items-start">
              <span class="material-symbols-outlined text-blue-600 dark:text-blue-400 text-lg mt-0.5">
                check_circle
              </span>
              <div class="text-sm text-blue-800 dark:text-blue-200">
                <p class="font-medium">This account is already connected (no need to import again)</p>
                <p class="text-xs mt-0.5 opacity-80">
                  UID: {detectResult.uid || "—"} · Status: {existingConnection.testStatus === "active" ? "Active" : "Untested"}
                </p>
              </div>
            </div>
          </div>
        {:else}
          <div class="bg-green-50 dark:bg-green-900/20 p-3 rounded-lg border border-green-200 dark:border-green-800">
            <div class="flex gap-2.5 items-start">
              <span class="material-symbols-outlined text-green-700 dark:text-green-400 text-lg mt-0.5">
                check_circle
              </span>
              <div class="text-sm text-green-800 dark:text-green-200">
                <p class="font-medium">Xiaomi MiMo Desktop credentials found!</p>
                <p class="text-xs mt-0.5 opacity-80">
                  UID: {detectResult.uid || "—"} · Source: {detectResult.source?.split(/[\\/]/).pop()}
                </p>
              </div>
            </div>
          </div>
        {/if}

        {#if error}
          <div class="bg-red-50 dark:bg-red-900/20 p-2.5 rounded-lg border border-red-200 dark:border-red-800">
            <p class="text-xs text-red-600 dark:text-red-400">{translate(error)}</p>
          </div>
        {/if}

        <div class="flex gap-2">
          <Button onClick={handleImportLocal} variant={existingConnection ? "outline" : "primary"} fullWidth>
            {existingConnection ? "Re-sync local credentials" : "Connect with local credentials"}
          </Button>
          <Button onClick={onClose} variant="ghost" fullWidth>
            {existingConnection ? "Close" : "Cancel"}
          </Button>
        </div>

        <div class="relative my-1">
          <div class="absolute inset-0 flex items-center">
            <div class="w-full border-t border-border"></div>
          </div>
          <div class="relative flex justify-center text-xs text-text-muted">
            <span class="bg-surface px-2">or</span>
          </div>
        </div>

        {@render serverLoginCard()}
      </div>
    {/if}

    {#if phase === "not-found"}
      <div class="flex flex-col gap-3">
        <div class="bg-amber-50 dark:bg-amber-900/20 p-3 rounded-lg border border-amber-200 dark:border-amber-800">
          <div class="flex gap-2.5 items-start">
            <span class="material-symbols-outlined text-amber-700 dark:text-amber-400 text-lg mt-0.5">info</span>
            <div class="text-sm text-amber-800 dark:text-amber-200">
              <p class="font-medium">No local Desktop credentials found</p>
              <p class="text-xs mt-0.5 opacity-80">
                You can still sign in via browser — no Desktop client needed.
              </p>
            </div>
          </div>
        </div>

        {@render serverLoginCard()}

        <div class="mt-1">
          <Button onClick={onClose} variant="ghost" fullWidth>
            Cancel
          </Button>
        </div>
      </div>
    {/if}

    {#if showClusterModal}
      <div class="fixed inset-0 z-[60] flex items-center justify-center p-4 lg-scrim fade-in">
        <div role="dialog" aria-modal="true" aria-label="Select account cluster" tabindex="-1" class="relative w-full max-w-sm lg-glass-strong rounded-[28px] p-5 flex flex-col gap-3.5 lg-materialize">
          <div class="flex items-center justify-between">
            <div class="flex items-center gap-2">
              <span class="material-symbols-outlined text-primary text-lg">public</span>
              <h3 class="text-sm font-semibold">Select account cluster</h3>
            </div>
            <button
              type="button"
              onclick={() => (showClusterModal = false)}
              aria-label="Close cluster selection"
              class="text-text-muted hover:text-text-primary p-2 rounded-full transition-colors cursor-pointer"
            >
              <span class="material-symbols-outlined text-lg">close</span>
            </button>
          </div>

          <p class="text-xs text-text-muted">Choose the region cluster of your Xiaomi account:</p>

          <div class="flex flex-col gap-2">
            {#each CLUSTERS as c (c.id)}
              <button
                type="button"
                onclick={() => startSessionLogin(c.id)}
                class="p-3 rounded-lg border border-border hover:border-primary hover:bg-primary/5 transition-all text-left flex items-start gap-3 group cursor-pointer"
              >
                <span class="text-2xl mt-0.5">{c.flag}</span>
                <div class="flex-1 min-w-0">
                  <div class="text-sm font-semibold group-hover:text-primary transition-colors">
                    {c.name}
                  </div>
                  <div class="text-xs text-text-muted mt-0.5">{c.host}</div>
                </div>
              </button>
            {/each}
          </div>

          <Button onClick={() => (showClusterModal = false)} variant="ghost" size="sm" fullWidth>
            Cancel
          </Button>
        </div>
      </div>
    {/if}
  </div>
</Modal>
