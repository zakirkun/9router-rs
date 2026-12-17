<script module>
  // Client mirror of open-sse/services/webLoginConfig.js keys — the server list
  // stays authoritative (POST rejects anything not configured there).
  export const WEB_LOGIN_PROVIDERS = new Set([
    "grok-web",
    "chatgpt-web",
    "gemini-web",
    "muse-web",
    "deepseek-web",
    "uc-web",
  ]);
</script>

<script>
  import { onDestroy } from "svelte";
  import { Button, Modal } from "$lib/shared/components";
  import { translate } from "$lib/i18n/runtime";

  const PROFILE_ICON_BY_NAME = {
    default: "person",
    grok: "bolt",
    work: "work",
    personal: "home",
  };

  function profileIcon(name) {
    const lower = String(name).toLowerCase();
    for (const [key, icon] of Object.entries(PROFILE_ICON_BY_NAME)) {
      if (lower.includes(key)) return icon;
    }
    return "folder_shared";
  }

  const STAGES = [
    { key: "opening", label: "Opening browser window", icon: "open_in_new" },
    { key: "waiting", label: "Waiting for you to log in", icon: "hourglass_top" },
    { key: "saving", label: "Saving connection", icon: "save" },
  ];

  /**
   * "Login via browser" for web-cookie providers: opens a HEADED Chrome window
   * on a SHARED browser profile (one Google login serves every provider via
   * "Continue with Google"), polls the capture session and auto-creates the
   * connection. No cookie ever reaches this component — only status.
   */
  let { providerId, onConnected = undefined, size = "sm" } = $props();

  let open = $state(false);
  let phase = $state("idle"); // idle | opening | waiting | success | error
  let message = $state("");
  let profiles = $state(["default"]);
  let profile = $state("default");
  let timerRef = null;
  let closeTimerRef = null;

  const stopPolling = () => {
    if (timerRef) {
      clearInterval(timerRef);
      timerRef = null;
    }
  };

  onDestroy(() => {
    stopPolling();
    if (closeTimerRef) clearTimeout(closeTimerRef);
  });

  $effect(() => {
    const isOpen = open;
    const pid = providerId;
    if (!isOpen) return;
    let cancelled = false;
    fetch("/api/providers/web-login", { cache: "no-store" })
      .then((res) => res.json())
      .then((data) => {
        if (cancelled || !Array.isArray(data.profiles)) return;
        const saved = typeof window !== "undefined" ? window.localStorage.getItem(`weblogin:profile:${pid}`) : null;
        const list = data.profiles.includes("default") ? data.profiles : ["default", ...data.profiles];
        profiles = list;
        profile = saved && list.includes(saved) ? saved : "default";
      })
      .catch(() => {});
    return () => { cancelled = true; };
  });

  const pickProfile = (value) => {
    profile = value;
    if (typeof window !== "undefined") window.localStorage.setItem(`weblogin:profile:${providerId}`, value);
  };

  const busy = $derived(phase === "opening" || phase === "waiting");

  const handleClose = () => {
    if (busy) return;
    stopPolling();
    open = false;
    if (phase === "error") {
      phase = "idle";
      message = "";
    }
  };

  const poll = () => {
    stopPolling();
    timerRef = setInterval(async () => {
      try {
        const res = await fetch(`/api/providers/web-login?provider=${encodeURIComponent(providerId)}`, { cache: "no-store" });
        const data = await res.json();
        if (data.status === "success") {
          stopPolling();
          phase = "success";
          message = data.email ? `${translate("Signed in as")} ${data.email}` : "Connection saved";
          if (typeof onConnected === "function") onConnected();
          // Let the "signed in" line register, then close itself — the user has
          // no action left to take in this dialog.
          closeTimerRef = setTimeout(() => {
            open = false;
            message = "";
          }, 1500);
        } else if (data.status === "error" || data.status === "timeout" || data.status === "cancelled") {
          stopPolling();
          phase = "error";
          message = data.error || translate("Login failed");
        } else {
          if (phase === "opening") phase = "waiting";
        }
      } catch {
        // transient network hiccup — keep polling
      }
    }, 2000);
  };

  const handleStart = async () => {
    phase = "opening";
    message = "";
    try {
      const res = await fetch("/api/providers/web-login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider: providerId, profile }),
      });
      const data = await res.json();
      if (!res.ok) {
        phase = "error";
        message = data.error || translate("Failed to start login");
        return;
      }
      phase = "waiting";
      message = translate("A browser window has opened — log in there, this page updates itself.");
      poll();
    } catch (error) {
      phase = "error";
      message = error?.message || translate("Failed to start login");
    }
  };

  const handleCancel = () => {
    fetch(`/api/providers/web-login?provider=${encodeURIComponent(providerId)}`, { method: "DELETE" }).catch(() => {});
    stopPolling();
    phase = "idle";
    message = "";
  };

  const handleNewProfile = () => {
    const name = window.prompt(translate("New browser profile name (e.g. work, personal):"), "");
    if (!name) return;
    const cleaned = name.trim().replace(/[^a-zA-Z0-9_-]/g, "-").slice(0, 40);
    if (!cleaned) return;
    profiles = profiles.includes(cleaned) ? profiles : [...profiles, cleaned];
    pickProfile(cleaned);
  };

  const activeStage = $derived(phase === "opening" ? 0 : phase === "waiting" ? 1 : phase === "success" ? 2 : -1);
</script>

<Button
  {size}
  icon={phase === "success" ? "check_circle" : "language"}
  variant="secondary"
  onClick={() => {
    phase = "idle";
    message = "";
    open = true;
  }}
  title={translate("Open a browser window, log in by hand — the cookie is captured automatically")}
>
  {phase === "success" ? translate("Connected") : translate("Login via Browser")}
</Button>

<Modal isOpen={open} onClose={handleClose} title={translate("Login via Browser")} size="sm">
  <div class="flex flex-col gap-4">
    <p class="text-xs text-text-muted">
      {translate(
        "A Chrome window opens on a shared browser profile. Log in there — the session is captured automatically. One Google login in a profile makes every other provider a single “Continue with Google” click."
      )}
    </p>

    <div>
      <div class="mb-2 flex items-center justify-between">
        <span class="text-xs font-medium uppercase tracking-wide text-text-muted">
          {translate("Browser profile")}
        </span>
        <button
          type="button"
          onclick={handleNewProfile}
          disabled={busy}
          class="flex items-center gap-1 text-xs text-primary hover:underline disabled:opacity-50"
        >
          <span class="material-symbols-outlined text-[14px]">add</span>
          {translate("New profile")}
        </button>
      </div>
      <div class="grid grid-cols-2 gap-2">
        {#each profiles as name (name)}
          {@const selected = name === profile}
          <button
            type="button"
            disabled={busy}
            onclick={() => pickProfile(name)}
            class={`flex items-center gap-2 rounded border border-accent/30 bg-sidebar p-2 text-left text-sm transition-colors focus:outline-none focus:ring-1 focus:ring-primary disabled:opacity-50 ${
              selected ? "border-brand-500 ring-1 ring-primary" : "hover:border-accent/60"
            }`}
          >
            <span class="material-symbols-outlined text-[18px] text-text-muted">{profileIcon(name)}</span>
            <span class="min-w-0 flex-1 truncate">{name}</span>
            {#if selected}
              <span class="material-symbols-outlined text-[16px] text-primary">check_circle</span>
            {/if}
          </button>
        {/each}
      </div>
    </div>

    {#if phase !== "idle"}
      <div class="rounded border border-accent/20 bg-sidebar/50 p-3">
        {#if phase === "success"}
          <div class="flex items-center gap-2 text-sm font-medium text-green-600 dark:text-green-400">
            <span class="material-symbols-outlined text-[18px]">check_circle</span>
            ✓ {message || translate("Connection saved")}
          </div>
        {:else if phase === "error"}
          <div class="flex flex-col gap-1">
            <div class="flex items-center gap-2 text-sm font-medium text-amber-600 dark:text-amber-400">
              <span class="material-symbols-outlined text-[18px]">error</span>
              {translate("Login failed")}
            </div>
            {#if message}
              <p class="pl-6 text-xs text-red-500 break-words">{message}</p>
            {/if}
          </div>
        {:else}
          <ol class="flex flex-col gap-2">
            {#each STAGES as stage, index (stage.key)}
              {@const done = index < activeStage}
              {@const active = index === activeStage}
              <li
                class={`flex items-center gap-2 text-sm ${
                  done ? "text-green-600 dark:text-green-400" : active ? "text-primary" : "text-text-muted opacity-50"
                }`}
              >
                <span class={`material-symbols-outlined text-[18px] ${active ? "animate-pulse" : ""}`}>
                  {done ? "check_circle" : stage.icon}
                </span>
                {translate(stage.label)}
              </li>
            {/each}
            {#if message}
              <li class="pl-6 text-xs text-text-muted">{message}</li>
            {/if}
          </ol>
        {/if}
      </div>
    {/if}

    <div class="flex gap-2">
      {#if phase === "success"}
        <Button onClick={handleClose} fullWidth>{translate("Done")}</Button>
      {:else if busy}
        <Button onClick={handleCancel} variant="ghost" fullWidth>{translate("Cancel")}</Button>
      {:else}
        <Button onClick={handleStart} fullWidth disabled={phase === "error" && !message}>
          {translate("Open Browser & Login")}
        </Button>
        <Button onClick={handleClose} variant="ghost" fullWidth disabled={busy}>
          {translate("Close")}
        </Button>
      {/if}
    </div>
  </div>
</Modal>
