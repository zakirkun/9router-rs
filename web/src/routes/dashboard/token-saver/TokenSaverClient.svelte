<script>
  import { onMount, untrack } from "svelte";
  import { Card, Button, Input, Modal, Toggle, ConfirmModal } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { getCurrentLocale, onLocaleChange, translate } from "$lib/i18n/runtime";
  import {
    WENYAN_LOCALES,
    CAVEMAN_LEVELS,
    PONYTAIL_LEVELS,
  } from "../endpoint/endpointConstants";
  import CustomPromptPresets from "./CustomPromptPresets.svelte";

  let rtkEnabled = $state(true);
  let headroomEnabled = $state(false);
  let headroomUrl = $state("http://localhost:8787");
  let headroomTimeoutMs = $state(3000);
  let headroomStatus = $state({
    installed: false,
    running: false,
    python: null,
    loading: true,
  });
  let showHeadroomInstallModal = $state(false);
  let headroomActionLoading = $state(false);
  let headroomActionError = $state("");
  let headroomExtras = $state({
    version: null,
    extras: { code: false, ml: false },
    available: ["code", "ml"],
    loading: false,
  });
  let pendingExtras = $state([]);
  let extrasActionLoading = $state(false);
  let extrasActionError = $state("");
  let removingExtra = $state(null);
  let installLog = $state("");
  let extrasConfirm = $state(null);
  let codeAware = $state(false);
  let kompress = $state(true);
  let restartingProxy = $state(false);
  let logPollTimer = null;
  let cavemanEnabled = $state(false);
  let cavemanLevel = $state("full");
  let ponytailEnabled = $state(false);
  let ponytailLevel = $state("full");
  let promptSettings = $state(null);
  let reaAllowEnabled = $state(false);
  let pxpipeEnabled = $state(false);
  let pxpipeMinChars = $state(25000);
  let pxpipeStatus = $state({
    installed: false,
    installing: false,
    running: false,
    version: null,
    loading: true,
  });
  let pxpipeHealth = $state(null);
  let showPxpipeModal = $state(false);
  let pxpipeActionLoading = $state(false);
  let pxpipeActionError = $state("");
  let locale = $state("en");

  const clip = useCopyToClipboard();

  const isWenyanLocale = $derived(WENYAN_LOCALES.includes(locale));
  const visibleCavemanLevels = $derived(
    isWenyanLocale ? CAVEMAN_LEVELS : CAVEMAN_LEVELS.filter((lvl) => !lvl.wenyan)
  );

  $effect(() => {
    const wenyan = isWenyanLocale;
    const lvlId = cavemanLevel;
    const current = CAVEMAN_LEVELS.find((lvl) => lvl.id === lvlId);
    if (current?.wenyan && !wenyan) {
      untrack(() => {
        cavemanLevel = "ultra";
        patchSetting({ cavemanLevel: "ultra" });
      });
    }
  });

  async function patchSetting(patch) {
    try {
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
    } catch (error) {
      console.log("Error updating setting:", error);
    }
  }

  async function handleRtkEnabled(value) {
    try {
      const res = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ rtkEnabled: value }),
      });
      if (res.ok) rtkEnabled = value;
    } catch (error) {
      console.log("Error updating rtkEnabled:", error);
    }
  }

  function handleCavemanEnabled(value) {
    cavemanEnabled = value;
    patchSetting({ cavemanEnabled: value });
  }

  function handleHeadroomEnabled(value) {
    const nextUrl = headroomUrl.trim() || "http://localhost:8787";
    headroomUrl = nextUrl;
    headroomEnabled = value;
    patchSetting({ headroomEnabled: value, headroomUrl: nextUrl });
  }

  async function handleHeadroomUrlBlur() {
    const next = headroomUrl.trim() || "http://localhost:8787";
    headroomUrl = next;
    await patchSetting({ headroomUrl: next });
    refreshHeadroomStatus();
  }

  async function refreshHeadroomStatus() {
    headroomStatus = { ...headroomStatus, loading: true };
    try {
      const res = await fetch("/api/headroom/status", {
        headers: { "Cache-Control": "no-store" },
      });
      const data = await res.json();
      headroomStatus = { ...data, loading: false };
      if (!data?.installed) {
        headroomExtras = {
          version: null,
          extras: { code: false, ml: false },
          available: ["code", "ml"],
          loading: false,
        };
        pendingExtras = [];
        return;
      }
      try {
        const er = await fetch("/api/headroom/extras", {
          headers: { "Cache-Control": "no-store" },
        });
        if (!er.ok) throw new Error("extras status failed");
        const ed = await er.json();
        headroomExtras = {
          ...headroomExtras,
          version: ed.version ?? null,
          extras: ed.extras || { code: false, ml: false },
          available: ed.available || ["code", "ml"],
          loading: false,
        };
        pendingExtras = [];
      } catch {
        headroomExtras = {
          version: null,
          extras: { code: false, ml: false },
          available: ["code", "ml"],
          loading: false,
        };
        pendingExtras = [];
      }
    } catch {
      headroomStatus = {
        installed: false,
        running: false,
        python: null,
        loading: false,
      };
      headroomExtras = {
        version: null,
        extras: { code: false, ml: false },
        available: ["code", "ml"],
        loading: false,
      };
      pendingExtras = [];
    }
  }

  async function handleHeadroomStart() {
    headroomActionError = "";
    headroomActionLoading = true;
    try {
      const res = await fetch("/api/headroom/start", { method: "POST" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || "Failed to start proxy");
      await refreshHeadroomStatus();
    } catch (e) {
      headroomActionError = e.message;
    } finally {
      headroomActionLoading = false;
    }
  }

  async function handleHeadroomStop() {
    headroomActionLoading = true;
    try {
      await fetch("/api/headroom/stop", { method: "POST" });
      await refreshHeadroomStatus();
    } finally {
      headroomActionLoading = false;
    }
  }

  function togglePendingExtra(extra) {
    pendingExtras = pendingExtras.includes(extra)
      ? pendingExtras.filter((e) => e !== extra)
      : [...pendingExtras, extra];
  }

  // Poll the install log tail while a pip install/uninstall is running.
  function startLogPolling() {
    installLog = "";
    if (logPollTimer) clearInterval(logPollTimer);
    const tick = async () => {
      try {
        const r = await fetch("/api/headroom/extras?log=1", {
          headers: { "Cache-Control": "no-store" },
        });
        const d = await r.json().catch(() => ({}));
        if (typeof d.log === "string") installLog = d.log;
      } catch { /* ignore transient poll errors */ }
    };
    tick();
    logPollTimer = setInterval(tick, 1500);
  }

  function stopLogPolling() {
    if (logPollTimer) {
      clearInterval(logPollTimer);
      logPollTimer = null;
    }
  }

  async function installExtrasConfirmed() {
    if (pendingExtras.length === 0) return;
    extrasActionLoading = true;
    extrasActionError = "";
    startLogPolling();
    try {
      const res = await fetch("/api/headroom/extras", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ extras: pendingExtras }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || "Install failed");
      headroomExtras = {
        ...headroomExtras,
        version: data.version ?? headroomExtras.version,
        extras: data.extras || headroomExtras.extras,
      };
      pendingExtras = [];
    } catch (e) {
      extrasActionError = e.message;
    } finally {
      stopLogPolling();
      extrasActionLoading = false;
    }
  }

  async function removeExtraConfirmed(extra) {
    removingExtra = extra;
    extrasActionError = "";
    startLogPolling();
    try {
      const res = await fetch("/api/headroom/extras", {
        method: "DELETE",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ extras: [extra] }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || "Remove failed");
      headroomExtras = {
        ...headroomExtras,
        version: data.version ?? headroomExtras.version,
        extras: data.extras || headroomExtras.extras,
      };
    } catch (e) {
      extrasActionError = e.message;
    } finally {
      stopLogPolling();
      removingExtra = null;
    }
  }

  function handleInstallExtras() {
    if (pendingExtras.length === 0) return;
    // Warn about the heavy ~1GB torch download before installing [ml].
    if (pendingExtras.includes("ml")) {
      extrasConfirm = {
        title: `${translate("Install")} [ml]`,
        message: "[ml] downloads ~1 GB (torch + huggingface-hub). Continue?",
        confirmText: "Install",
        variant: "primary",
        onConfirm: installExtrasConfirmed,
      };
      return;
    }
    installExtrasConfirmed();
  }

  function handleRemoveExtra(extra) {
    extrasConfirm = {
      title: `${translate("Remove")} [${extra}]`,
      message: `${translate("Remove")} [${extra}] ${translate("and its packages?")}`,
      confirmText: "Remove",
      variant: "danger",
      onConfirm: () => removeExtraConfirmed(extra),
    };
  }

  // Toggle an extra's active state (persist setting), then restart the proxy so
  // the new --code-aware / --disable-kompress flags take effect.
  async function toggleExtraActive(extra, value) {
    extrasActionError = "";
    if (extra === "code") codeAware = value;
    if (extra === "ml") kompress = value;
    const key = extra === "code" ? "headroomCodeAware" : "headroomKompress";
    await patchSetting({ [key]: value });
    if (!headroomStatus.running) return;
    restartingProxy = true;
    try {
      const res = await fetch("/api/headroom/restart", { method: "POST" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || "Restart failed");
      await refreshHeadroomStatus();
    } catch (e) {
      extrasActionError = e.message;
    } finally {
      restartingProxy = false;
    }
  }

  function handleCavemanLevel(level) {
    cavemanLevel = level;
    patchSetting({ cavemanLevel: level });
  }

  function handlePonytailEnabled(value) {
    ponytailEnabled = value;
    patchSetting({ ponytailEnabled: value });
  }

  function handlePonytailLevel(level) {
    ponytailLevel = level;
    patchSetting({ ponytailLevel: level });
  }

  function handleReaAllowEnabled(value) {
    reaAllowEnabled = value;
    patchSetting({ reaAllowEnabled: value });
  }

  async function refreshPxpipeStatus() {
    pxpipeStatus = { ...pxpipeStatus, loading: true };
    try {
      const res = await fetch("/api/pxpipe/status", {
        headers: { "Cache-Control": "no-store" },
      });
      const data = await res.json();
      pxpipeStatus = { ...data, loading: false };
      if (typeof data.minChars === "number") pxpipeMinChars = data.minChars;
    } catch {
      pxpipeStatus = { installed: false, installing: false, running: false, version: null, loading: false };
    }
  }

  async function runPxpipeHealth() {
    try {
      const res = await fetch("/api/pxpipe/health", { method: "POST" });
      pxpipeHealth = await res.json();
    } catch (e) {
      pxpipeHealth = { healthy: false, checks: [], error: e.message };
    }
  }

  async function pxpipeAction(endpoint) {
    pxpipeActionError = "";
    pxpipeActionLoading = true;
    try {
      const res = await fetch(`/api/pxpipe/${endpoint}`, { method: "POST" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || `PXPIPE ${endpoint} failed`);
      await refreshPxpipeStatus();
      await runPxpipeHealth();
    } catch (e) {
      pxpipeActionError = e.message;
    } finally {
      pxpipeActionLoading = false;
    }
  }

  function handlePxpipeEnabled(value) {
    pxpipeEnabled = value;
    patchSetting({ pxpipeEnabled: value });
  }

  function handlePxpipeMinCharsBlur() {
    const next = Math.max(0, Number(pxpipeMinChars) || 25000);
    pxpipeMinChars = next;
    patchSetting({ pxpipeMinChars: next });
  }

  function handleHeadroomTimeoutBlur() {
    const raw = Math.round(Number(headroomTimeoutMs));
    const next = Number.isFinite(raw) && raw > 0 ? raw : 3000;
    headroomTimeoutMs = next;
    patchSetting({ headroomTimeoutMs: next });
  }

  onMount(() => {
    locale = getCurrentLocale();
    const unsubLocale = onLocaleChange(() => {
      locale = getCurrentLocale();
    });

    (async () => {
      try {
        const res = await fetch("/api/settings");
        if (res.ok) {
          const data = await res.json();
          rtkEnabled = data.rtkEnabled !== false;
          headroomEnabled = !!data.headroomEnabled;
          headroomUrl = data.headroomUrl || "http://localhost:8787";
          if (typeof data.headroomTimeoutMs === "number") headroomTimeoutMs = data.headroomTimeoutMs;
          codeAware = data.headroomCodeAware === true;
          kompress = data.headroomKompress !== false;
          cavemanEnabled = !!data.cavemanEnabled;
          cavemanLevel = data.cavemanLevel || "full";
          ponytailEnabled = !!data.ponytailEnabled;
          ponytailLevel = data.ponytailLevel || "full";
          promptSettings = { enabled: !!data.customPromptEnabled, ...data.customPromptConfig };
          reaAllowEnabled = !!data.reaAllowEnabled;
          pxpipeEnabled = !!data.pxpipeEnabled;
          if (typeof data.pxpipeMinChars === "number") pxpipeMinChars = data.pxpipeMinChars;
          refreshHeadroomStatus();
          // PRD: run the PXPIPE health check automatically when the page opens
          refreshPxpipeStatus().then(runPxpipeHealth);
        }
      } catch {}
    })();

    return () => {
      unsubLocale?.();
      stopLogPolling();
    };
  });

  const headroomRunning = $derived(!!headroomStatus.running);
  const headroomStatusLabel = $derived(
    headroomStatus.loading
      ? "Checking…"
      : headroomRunning
        ? "Running"
        : headroomStatus.localUrl !== false && !headroomStatus.installed
          ? "Not installed"
          : headroomStatus.localUrl !== false
            ? "Stopped"
            : "External"
  );
  const headroomLocalUrl = $derived(headroomStatus.localUrl !== false);
  const headroomCanStart = $derived(!!headroomStatus.canStart);
  const headroomManaged = $derived(headroomLocalUrl && !!headroomStatus.managedPid);

  const pxpipeHealthy = $derived(pxpipeHealth?.healthy === true);
  const pxpipeStatusLabel = $derived(
    pxpipeStatus.loading
      ? "Checking…"
      : pxpipeStatus.installing
        ? "Installing…"
        : !pxpipeStatus.installed
          ? "Not installed"
          : pxpipeHealthy
            ? "Healthy"
            : pxpipeStatus.running
              ? "Running"
              : "Stopped"
  );
  const pxpipeChipClass = $derived(
    pxpipeHealthy || pxpipeStatus.running
      ? "bg-success/15 text-success"
      : "bg-warning/15 text-warning"
  );
</script>

<div class="space-y-6 p-6">
  <Card id="rtk">
    <div class="flex items-center justify-between mb-2">
      <h2 class="text-lg font-semibold flex items-center gap-2">
        <span class="material-symbols-outlined text-primary">
          bolt
        </span>
        Token Saver
      </h2>
    </div>
    <div class="flex items-center justify-between pt-2 pb-4 border-b border-border gap-4">
      <div class="min-w-0 flex-1">
        <p class="font-medium">
          Compress tool output{" "}
          <a
            href="https://github.com/rtk-ai/rtk"
            target="_blank"
            rel="noreferrer"
            class="text-xs font-normal text-primary underline hover:opacity-80"
          >
            (RTK)
          </a>
        </p>
        <p class="text-sm text-text-muted">
          git/grep/ls/tree/logs → 60-90% fewer input tokens
        </p>
      </div>
      <Toggle
        checked={rtkEnabled}
        onChange={() => handleRtkEnabled(!rtkEnabled)}
      />
    </div>
    <div class="flex items-center justify-between py-4 gap-4 flex-wrap">
      <div class="min-w-0 flex-1">
        <div class="flex items-center gap-3 flex-wrap">
          <p class="font-medium">
            Compress context{" "}
            <a
              href="https://github.com/chopratejas/headroom"
              target="_blank"
              rel="noreferrer"
              class="text-xs font-normal text-primary underline hover:opacity-80"
            >
              (Headroom)
            </a>
          </p>
          <span
            class={`text-xs px-2 py-0.5 rounded ${headroomRunning ? "bg-success/15 text-success" : "bg-warning/15 text-warning"}`}
          >
            {headroomStatusLabel}
          </span>
          <button
            type="button"
            onclick={() => (showHeadroomInstallModal = true)}
            class="text-xs text-primary underline hover:opacity-80"
          >
            {headroomRunning ? "Manage" : "Setup"}
          </button>
        </div>
        <p class="text-sm text-text-muted mt-1">
          Compress prompts via /v1/compress before routing to the model
        </p>
      </div>
      <Toggle
        checked={headroomEnabled}
        onChange={() => handleHeadroomEnabled(!headroomEnabled)}
      />
    </div>
    {#if headroomStatus.installed}
      <div class="mb-3 ml-1 pl-3 pb-4 border-l-2 border-border">
        <div class="flex items-center gap-2 flex-wrap">
          <span class="text-xs text-text-muted">
            Compression extras{headroomExtras.version ? ` · v${headroomExtras.version}` : ""}:
          </span>
          {#each headroomExtras.available as extra (extra)}
            {@const installed = !!headroomExtras.extras[extra]}
            {@const pending = pendingExtras.includes(extra)}
            {@const extraTitle =
              extra === "code"
                ? "tree-sitter AST compression for code responses"
                : "Kompress-v2 HF model for prose/agentic traces (~+1GB)"}

            {#if installed}
              {@const active = extra === "code" ? codeAware : kompress}
              <div
                class="flex items-center gap-1.5 text-xs px-2 py-1 rounded border border-success/40 bg-success/5 text-text-main"
                title={extraTitle}
              >
                <Toggle
                  size="sm"
                  checked={active}
                  disabled={restartingProxy}
                  onChange={() => toggleExtraActive(extra, !active)}
                />
                <span class="font-medium">[{extra}]</span>
                <button
                  type="button"
                  onclick={() => handleRemoveExtra(extra)}
                  disabled={removingExtra === extra}
                  class="ml-1 text-error underline hover:opacity-80 disabled:opacity-50"
                  title={`${translate("Uninstall")} [${extra}]`}
                >
                  {removingExtra === extra ? "Uninstalling…" : "Uninstall"}
                </button>
              </div>
            {:else}
              <label
                class={`flex items-center gap-1.5 text-xs px-2 py-1 rounded border cursor-pointer transition-colors ${
                  pending
                    ? "border-primary bg-primary/10 text-primary"
                    : "border-border text-text-muted hover:bg-surface-2"
                }`}
                title={extraTitle}
              >
                <input
                  type="checkbox"
                  class="w-3 h-3"
                  checked={pending}
                  onchange={() => togglePendingExtra(extra)}
                />
                <span class="font-medium">[{extra}]</span>
                <span class="opacity-70">not installed</span>
              </label>
            {/if}
          {/each}
          {#if pendingExtras.length > 0}
            <button
              type="button"
              onclick={handleInstallExtras}
              disabled={extrasActionLoading}
              class="text-xs px-2.5 py-1 rounded bg-primary text-white hover:opacity-90 disabled:opacity-50"
            >
              {extrasActionLoading
                ? "Installing…"
                : `${translate("Install")} [proxy,${pendingExtras.join(",")}]`}
            </button>
          {/if}
        </div>
        {#if extrasActionError}
          <p class="text-xs text-error mt-1">{extrasActionError}</p>
        {/if}
        {#if restartingProxy}
          <p class="text-xs text-text-muted mt-1">Restarting proxy…</p>
        {/if}
        {#if (extrasActionLoading || removingExtra) && installLog}
          <pre class="mt-2 max-h-32 overflow-auto rounded bg-surface-2 p-2 text-[10px] leading-tight text-text-muted whitespace-pre-wrap">
            {installLog}
          </pre>
        {/if}
        <p class="text-xs text-text-muted mt-1">
          Installing adds the package; use <code>on</code>/<code>off</code>{" "}
          to activate it (restarts the proxy). Default install is{" "}
          <code>[proxy]</code> only (SmartCrusher for JSON). Adding{" "}
          <code>[code]</code> enables AST compression
          (Python/JS/TS/Go/Rust/Java/C/C++/Perl). Adding <code>[ml]</code>{" "}
          enables the Kompress-v2 HF model for prose/agentic traces but
          adds ~1 GB (torch + huggingface-hub).
        </p>
      </div>
    {/if}
    <div class="flex items-center justify-between pt-4 border-t border-border gap-4 flex-wrap">
      <div class="min-w-0 flex-1">
        <p class="font-medium">
          Compress LLM output{" "}
          <a
            href="https://github.com/JuliusBrussee/caveman"
            target="_blank"
            rel="noreferrer"
            class="text-xs font-normal text-primary underline hover:opacity-80"
          >
            (Caveman)
          </a>
        </p>
        <p class="text-sm text-text-muted">
          Terse-style system prompt → ~65% fewer output tokens (up to 87%)
        </p>
      </div>
      <div class="flex items-center gap-3 shrink-0">
        {#if cavemanEnabled}
          <div class="flex flex-col items-end gap-1">
            <div class="flex items-center gap-1.5">
              {#each visibleCavemanLevels as lvl (lvl.id)}
                <button
                  type="button"
                  aria-pressed={cavemanLevel === lvl.id}
                  onclick={() => handleCavemanLevel(lvl.id)}
                  class={`px-3 py-1.5 rounded-full text-xs font-medium border transition-colors ${
                    cavemanLevel === lvl.id
                      ? "bg-primary/10 text-primary border-primary/40"
                      : "bg-transparent border-border text-text-muted hover:bg-surface-2"
                  }`}
                  title={lvl.desc}
                >
                  {lvl.label}
                </button>
              {/each}
            </div>
            <p class="text-xs text-primary">
              {CAVEMAN_LEVELS.find((lvl) => lvl.id === cavemanLevel)?.desc}
            </p>
          </div>
        {/if}
        <Toggle
          checked={cavemanEnabled}
          onChange={() => handleCavemanEnabled(!cavemanEnabled)}
        />
      </div>
    </div>
    <div class="flex items-center justify-between pt-4 mt-4 border-t border-border gap-4 flex-wrap">
      <div class="min-w-0 flex-1">
        <p class="font-medium">
          Lazy senior dev{" "}
          <a
            href="https://github.com/DietrichGebert/ponytail"
            target="_blank"
            rel="noreferrer"
            class="text-xs font-normal text-primary underline hover:opacity-80"
          >
            (Ponytail)
          </a>
        </p>
        <p class="text-sm text-text-muted">
          Bias the model toward minimal code: YAGNI, reuse stdlib,
          deletion over addition
        </p>
      </div>
      <div class="flex items-center gap-3 shrink-0">
        {#if ponytailEnabled}
          <div class="flex flex-col items-end gap-1">
            <div class="flex items-center gap-1.5">
              {#each PONYTAIL_LEVELS as lvl (lvl.id)}
                <button
                  type="button"
                  aria-pressed={ponytailLevel === lvl.id}
                  onclick={() => handlePonytailLevel(lvl.id)}
                  class={`px-3 py-1.5 rounded-full text-xs font-medium border transition-colors ${
                    ponytailLevel === lvl.id
                      ? "bg-primary/10 text-primary border-primary/40"
                      : "bg-transparent border-border text-text-muted hover:bg-surface-2"
                  }`}
                  title={lvl.desc}
                >
                  {lvl.label}
                </button>
              {/each}
            </div>
            <p class="text-xs text-primary">
              {PONYTAIL_LEVELS.find((lvl) => lvl.id === ponytailLevel)?.desc}
            </p>
          </div>
        {/if}
        <Toggle
          checked={ponytailEnabled}
          onChange={() => handlePonytailEnabled(!ponytailEnabled)}
        />
      </div>
    </div>
    {#if promptSettings}
      <CustomPromptPresets settings={promptSettings} onChange={(next) => (promptSettings = next)} />
    {/if}
    <div class="flex items-center justify-between pt-4 mt-4 border-t border-border gap-4 flex-wrap">
      <div class="min-w-0 flex-1">
        <p class="font-medium">
          REA allow{" "}
          <a
            href="https://github.com/morluto/rea"
            target="_blank"
            rel="noreferrer"
            class="text-xs font-normal text-primary underline hover:opacity-80"
          >
            morluto/rea
          </a>
        </p>
        <p class="text-sm text-text-muted">
          Replaces the built-in security-policy paragraphs with REA
          reverse-engineering guidance and injects it into requests that
          carry none
        </p>
      </div>
      <Toggle
        checked={reaAllowEnabled}
        onChange={() => handleReaAllowEnabled(!reaAllowEnabled)}
      />
    </div>
    <!-- PXPIPE hidden from UI — experimental, not exposed to users yet -->
    {#if false}
      <div class="flex items-center justify-between pt-4 mt-4 border-t border-border gap-4 flex-wrap">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-3 flex-wrap">
            <p class="font-medium">
              Compress prompts as images{" "}
              <a
                href="https://github.com/teamchong/pxpipe"
                target="_blank"
                rel="noreferrer"
                class="text-xs font-normal text-primary underline hover:opacity-80"
              >
                (PXPIPE)
              </a>
            </p>
            <span class={`text-xs px-2 py-0.5 rounded ${pxpipeChipClass}`}>
              {pxpipeStatusLabel}
            </span>
            <button
              type="button"
              onclick={() => (showPxpipeModal = true)}
              class="text-xs text-primary underline hover:opacity-80"
            >
              {pxpipeStatus.installed ? "Manage" : "Setup"}
            </button>
            <a
              href="/dashboard/pxpipe"
              class="text-xs text-primary underline hover:opacity-80"
            >
              Dashboard
            </a>
          </div>
          <p class="text-sm text-text-muted mt-1">
            Transforms large textual context into optimized images before
            sending to the LLM. Ideal for huge prompts, tool outputs and long
            conversations.
          </p>
        </div>
        <Toggle
          checked={pxpipeEnabled}
          disabled={!pxpipeStatus.installed}
          onChange={() => handlePxpipeEnabled(!pxpipeEnabled)}
        />
      </div>
    {/if}
  </Card>

  <Modal
    isOpen={showHeadroomInstallModal}
    title={headroomRunning ? "Headroom" : "Setup Headroom"}
    onClose={() => (showHeadroomInstallModal = false)}
  >
    <div class="flex flex-col gap-4">
      <div class="flex items-center justify-between text-sm">
        <span>Status</span>
        <span class={headroomRunning ? "text-success" : "text-warning"}>
          {headroomStatusLabel}
        </span>
      </div>
      {#if headroomRunning}
        <a
          href="/api/headroom/proxy/dashboard"
          target="_blank"
          rel="noreferrer"
          class="w-full rounded border border-border px-4 py-2 text-center text-sm hover:bg-surface-2"
        >
          Open Headroom Dashboard
        </a>
      {/if}
      <div class="flex flex-col gap-1">
        <p class="text-sm font-medium">Proxy URL</p>
        <Input
          value={headroomUrl}
          onChange={(e) => (headroomUrl = e.target.value)}
          onblur={handleHeadroomUrlBlur}
          placeholder="http://localhost:8787"
          className="font-mono text-sm"
        />
        <p class="text-xs text-text-muted">
          Use a local proxy for Start/Stop, or an external Docker sidecar
          like http://headroom:8787.
        </p>
      </div>
      <div class="flex flex-col gap-1">
        <p class="text-sm font-medium">Timeout (ms)</p>
        <Input
          value={String(headroomTimeoutMs)}
          onChange={(e) => (headroomTimeoutMs = e.target.value)}
          onblur={handleHeadroomTimeoutBlur}
          placeholder="3000"
          className="font-mono text-sm"
        />
        <p class="text-xs text-text-muted">
          Request timeout in milliseconds. Defaults to 3000 ms.
        </p>
      </div>
      {#if headroomManaged}
        <Button
          onClick={handleHeadroomStop}
          variant="ghost"
          fullWidth
          disabled={headroomActionLoading}
        >
          {headroomActionLoading ? "Stopping…" : "Stop Headroom"}
        </Button>
      {:else if headroomRunning}
        <p class="text-sm text-success">
          Headroom proxy is reachable. You can enable the token saver.
        </p>
      {:else if headroomCanStart}
        <Button
          onClick={handleHeadroomStart}
          fullWidth
          disabled={headroomActionLoading}
        >
          {headroomActionLoading ? "Starting…" : "Start Headroom"}
        </Button>
      {:else if !headroomLocalUrl}
        <p class="text-sm text-warning">
          Start Headroom separately at the configured URL, then recheck.
        </p>
      {:else if !headroomStatus.python}
        <p class="text-sm text-warning">
          Python ≥ 3.10 required for local managed mode. Install Python
          first, or use an external proxy URL.
        </p>
      {:else}
        <div class="flex flex-col gap-1">
          <p class="text-sm font-medium">Install then click Start:</p>
          <div class="flex items-center gap-2">
            <pre class="flex-1 rounded bg-black/5 dark:bg-white/5 p-2 text-xs font-mono overflow-x-auto">{`pip install "headroom-ai[proxy]"`}</pre>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => clip.copy(`pip install "headroom-ai[proxy]"`)}
            >
              {clip.copied ? "Copied" : "Copy"}
            </Button>
          </div>
          <p class="text-sm text-text-muted">
            If pip reports an externally managed Python environment, install with{" "}
            <code>{`pipx install "headroom-ai[proxy]"`}</code>.
          </p>
        </div>
      {/if}
      {#if headroomActionError}
        <p class="text-sm text-warning">{headroomActionError}</p>
      {/if}
      <div class="flex gap-2">
        <Button
          onClick={() => refreshHeadroomStatus()}
          variant="ghost"
          fullWidth
        >
          Recheck
        </Button>
        <Button
          onClick={() => (showHeadroomInstallModal = false)}
          fullWidth
        >
          Done
        </Button>
      </div>
    </div>
  </Modal>

  <Modal
    isOpen={false}
    title={pxpipeStatus.installed ? "PXPIPE" : "Setup PXPIPE"}
    onClose={() => (showPxpipeModal = false)}
  >
    <div class="flex flex-col gap-4">
      <p class="text-sm text-text-muted">
        Compress prompts using multimodal encoding. Runs in-process — no
        extra server or environment variables required.
      </p>
      <div class="flex items-center justify-between text-sm">
        <span>Status</span>
        <span class={pxpipeHealthy || pxpipeStatus.running ? "text-success" : "text-warning"}>
          {pxpipeStatusLabel}{pxpipeStatus.version ? ` · v${pxpipeStatus.version}` : ""}
        </span>
      </div>
      {#if pxpipeHealth?.checks?.length > 0}
        <div class="flex flex-col gap-1 rounded border border-border p-3">
          <p class="text-sm font-medium mb-1">Health check</p>
          {#each pxpipeHealth.checks as check (check.id)}
            <div class="flex items-center justify-between text-xs">
              <span class={check.ok ? "text-success" : "text-warning"}>
                {check.ok ? "●" : "○"} {check.label}
              </span>
              {#if check.detail}
                <span class="text-text-muted font-mono truncate max-w-[50%]">{check.detail}</span>
              {/if}
            </div>
          {/each}
          {#if pxpipeHealth.error}
            <p class="text-xs text-warning mt-1">{pxpipeHealth.error}</p>
          {/if}
        </div>
      {/if}
      {#if !pxpipeStatus.installed}
        <div class="flex flex-col gap-2">
          <p class="text-sm text-warning">PXPIPE is not installed.</p>
          <Button
            onClick={() => pxpipeAction("install")}
            fullWidth
            disabled={pxpipeActionLoading || pxpipeStatus.installing}
          >
            {pxpipeActionLoading || pxpipeStatus.installing ? "Installing…" : "Install"}
          </Button>
          <p class="text-xs text-text-muted">
            Installs the npm package <code class="font-mono">pxpipe-proxy</code> into
            the 9Router data directory. May take a few minutes.
          </p>
        </div>
      {:else}
        <div class="grid grid-cols-2 gap-2">
          {#if pxpipeStatus.running}
            <Button onClick={() => pxpipeAction("restart")} variant="ghost" disabled={pxpipeActionLoading}>
              Restart
            </Button>
            <Button onClick={() => pxpipeAction("stop")} variant="ghost" disabled={pxpipeActionLoading}>
              Stop
            </Button>
          {:else}
            <Button onClick={() => pxpipeAction("start")} disabled={pxpipeActionLoading}>
              {pxpipeActionLoading ? "Starting…" : "Start"}
            </Button>
          {/if}
          <Button onClick={() => pxpipeAction("install")} variant="ghost" disabled={pxpipeActionLoading}>
            Repair
          </Button>
          <a
            href="/dashboard/pxpipe#logs"
            class="col-span-2 rounded border border-border px-4 py-2 text-center text-sm hover:bg-surface-2"
          >
            Open Logs
          </a>
        </div>
      {/if}
      <div class="flex flex-col gap-1">
        <p class="text-sm font-medium">Minimum prompt size (chars)</p>
        <Input
          value={String(pxpipeMinChars)}
          onChange={(e) => (pxpipeMinChars = e.target.value)}
          onblur={handlePxpipeMinCharsBlur}
          placeholder="25000"
          className="font-mono text-sm"
        />
        <p class="text-xs text-text-muted">
          Requests smaller than this bypass PXPIPE and are sent as-is.
        </p>
      </div>
      {#if pxpipeActionError}
        <p class="text-sm text-warning">{pxpipeActionError}</p>
      {/if}
      <div class="flex gap-2">
        <Button
          onClick={() => refreshPxpipeStatus().then(runPxpipeHealth)}
          variant="ghost"
          fullWidth
        >
          Recheck
        </Button>
        <Button onClick={() => (showPxpipeModal = false)} fullWidth>
          Done
        </Button>
      </div>
    </div>
  </Modal>

  <ConfirmModal
    isOpen={!!extrasConfirm}
    onClose={() => (extrasConfirm = null)}
    onConfirm={() => {
      const fn = extrasConfirm?.onConfirm;
      extrasConfirm = null;
      fn?.();
    }}
    title={extrasConfirm?.title}
    message={extrasConfirm?.message}
    confirmText={extrasConfirm?.confirmText}
    variant={extrasConfirm?.variant}
  />
</div>
