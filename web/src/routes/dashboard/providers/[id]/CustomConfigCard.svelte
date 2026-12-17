<script>
  import { Card, Badge } from "$lib/shared/components";
  import { useNotificationStore } from "$lib/store/notificationStore";

  // Mirrors the server-side gate in /api/providers/[id]/overrides — client check is UX only
  const BLOCKED_HEADERS = ["host", "content-length", "content-type", "connection", "transfer-encoding", "authorization", "cookie"];
  const HEADER_NAME_RE = /^[A-Za-z0-9-]+$/;

  let { providerId } = $props();

  let expanded = $state(false);
  let rows = $state([{ name: "", value: "" }]);
  let builtin = $state({});
  let hasOverride = $state(false);
  let saving = $state(false);

  $effect(() => {
    const pid = providerId;
    let cancelled = false;
    fetch(`/api/providers/${pid}/overrides`, { cache: "no-store" })
      .then((r) => (r.ok ? r.json() : null))
      .then((data) => {
        if (cancelled || !data) return;
        // Effective set = registry built-ins with user overrides layered on top
        const builtinHeaders = data.builtinHeaders || {};
        const effective = { ...builtinHeaders, ...(data.headers || {}) };
        const headerRows = Object.entries(effective).map(([name, value]) => ({ name, value }));
        builtin = builtinHeaders;
        rows = headerRows.length ? headerRows : [{ name: "", value: "" }];
        hasOverride = Object.keys(data.headers || {}).length > 0;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  });

  const setRow = (i, field, value) => {
    rows = rows.map((r, idx) => (idx === i ? { ...r, [field]: value } : r));
  };

  const save = async () => {
    const notify = useNotificationStore.getState();
    // Diff-on-save: only rows differing from the registry default become overrides,
    // so a code-side registry bump still wins for everything the user left alone.
    const headers = {};
    for (const r of rows.filter((r) => r.name.trim())) {
      const name = r.name.trim();
      if (!HEADER_NAME_RE.test(name)) {
        notify.error(`Invalid header name: ${name}`);
        return;
      }
      if (BLOCKED_HEADERS.includes(name.toLowerCase())) {
        notify.error(`Header ${name} cannot be overridden`);
        return;
      }
      if (name in headers) {
        notify.error(`Duplicate header name: ${name}`);
        return;
      }
      if (r.value !== builtin[name]) headers[name] = r.value;
    }

    saving = true;
    try {
      const res = await fetch(`/api/providers/${providerId}/overrides`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ headers }),
      });
      if (!res.ok) {
        const err = await res.json().catch(() => ({}));
        notify.error(err.error || "Failed to save");
        return;
      }
      hasOverride = Object.keys(headers).length > 0;
      notify.success("Custom headers saved");
    } finally {
      saving = false;
    }
  };

  const resetToBuiltin = () => {
    rows = Object.entries(builtin).map(([name, value]) => ({ name, value }));
  };
</script>

<!-- Only render when there is something to customize: registry headers or existing overrides -->
{#if Object.keys(builtin).length > 0 || hasOverride}
  <Card padding="xs">
    <button
      type="button"
      onclick={() => (expanded = !expanded)}
      class="flex w-full items-center justify-between text-left"
    >
      <div class="flex items-center gap-2">
        <span class="material-symbols-outlined text-primary text-[20px]">tune</span>
        <span class="text-sm font-semibold">Custom Headers</span>
        {#if hasOverride}
          <Badge variant="success" size="sm">Active</Badge>
        {/if}
      </div>
      <span class="material-symbols-outlined text-text-muted">
        {expanded ? "expand_less" : "expand_more"}
      </span>
    </button>

    {#if expanded}
      <div class="mt-3 border-t border-border pt-3">
        <div class="flex flex-col gap-2">
          {#each rows as row, i (i)}
            {@const overridden = row.name.trim() in builtin && row.value !== builtin[row.name.trim()]}
            <div class="flex items-center gap-2">
              <input
                value={row.name}
                oninput={(e) => setRow(i, "name", e.currentTarget.value)}
                placeholder="Header-Name"
                spellcheck={false}
                class="w-44 rounded-md border border-border bg-background px-2 py-1.5 text-sm focus:border-brand-500 focus:outline-none"
              />
              <input
                value={row.value}
                oninput={(e) => setRow(i, "value", e.currentTarget.value)}
                placeholder="Value"
                spellcheck={false}
                title={overridden ? "Overridden" : row.name.trim() in builtin ? "Registry default" : ""}
                class={`min-w-0 flex-1 rounded-md border bg-background px-2 py-1.5 text-sm focus:border-brand-500 focus:outline-none ${
                  overridden ? "border-amber-400/60" : "border-border"
                }`}
              />
              <button
                type="button"
                title="Remove header"
                onclick={() => (rows = rows.length > 1 ? rows.filter((_, idx) => idx !== i) : [{ name: "", value: "" }])}
                class="shrink-0 text-text-muted hover:text-red-500"
              >
                <span class="material-symbols-outlined text-[18px]">delete</span>
              </button>
            </div>
          {/each}
        </div>

        <div class="mt-3 flex items-center justify-between gap-2">
          <button
            type="button"
            onclick={() => (rows = [...rows, { name: "", value: "" }])}
            class="flex items-center gap-1 text-xs text-primary hover:underline"
          >
            <span class="material-symbols-outlined text-[16px]">add</span>
            Add header
          </button>
          <div class="flex gap-2">
            <button
              type="button"
              disabled={saving}
              onclick={resetToBuiltin}
              class="rounded-md border border-border px-3 py-1.5 text-xs hover:bg-black/[0.03] dark:hover:bg-white/[0.03] disabled:opacity-50"
            >
              Reset
            </button>
            <button
              type="button"
              disabled={saving}
              onclick={save}
              class="rounded-full bg-[#e56a4a] px-3 py-1.5 text-xs font-medium text-white hover:bg-[#c24a2f] disabled:opacity-50"
            >
              {saving ? "Saving..." : "Save"}
            </button>
          </div>
        </div>
      </div>
    {/if}
  </Card>
{/if}
