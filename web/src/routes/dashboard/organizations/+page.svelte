<script>
  import { onMount } from "svelte";
  import {
    Badge,
    Button,
    Card,
    ConfirmModal,
    Input,
    Modal,
    Toggle,
  } from "$lib/shared/components";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import {
    API_KEY_NAME_MAX_LENGTH,
    API_KEY_NOTE_MAX_LENGTH,
  } from "$lib/shared/constants/apiKeys.js";
  import KeyLimitFields, {
    limitFormFromKey,
    limitFormError,
    limitPayloadFromForm,
  } from "../endpoint/components/KeyLimitFields.svelte";
  import KeyLimitBadge from "../endpoint/components/KeyLimitBadge.svelte";

  const ORG_NAME_MAX_LENGTH = 100;
  const ORG_NOTE_MAX_LENGTH = 500;

  let organizations = $state([]);
  let selectedOrgId = $state("");
  let keys = $state([]);
  let loadingOrgs = $state(true);
  let loadingKeys = $state(false);
  let pageError = $state("");

  let orgModalOpen = $state(false);
  let editingOrgId = $state(null);
  let orgName = $state("");
  let orgNote = $state("");
  let orgActive = $state(true);
  let orgSaving = $state(false);
  let orgError = $state("");

  let keyModalOpen = $state(false);
  let editingKey = $state(null);
  let keyName = $state("");
  let keyNote = $state("");
  let keyOrgId = $state("");
  let keyLimits = $state(limitFormFromKey(null));
  let keySaving = $state(false);
  let keyError = $state("");

  let confirmState = $state(null);
  let visibleKeys = $state(new Set());

  const clip = useCopyToClipboard();

  const selectedOrg = $derived(
    organizations.find((org) => org.id === selectedOrgId) || null
  );

  async function loadKeys(orgId) {
    loadingKeys = true;
    try {
      const res = await fetch(
        `/api/organizations/${encodeURIComponent(orgId)}/keys`,
        { cache: "no-store" }
      );
      const data = await res.json().catch(() => ({}));
      if (selectedOrgId !== orgId) return;
      if (!res.ok) {
        keys = [];
        pageError = data.error || "Failed to load organization keys";
        return;
      }
      keys = Array.isArray(data.keys) ? data.keys : [];
    } catch {
      if (selectedOrgId === orgId) {
        keys = [];
        pageError = "Failed to load organization keys";
      }
    } finally {
      if (selectedOrgId === orgId) loadingKeys = false;
    }
  }

  async function loadOrganizations(preferredId = selectedOrgId) {
    loadingOrgs = true;
    try {
      const res = await fetch("/api/organizations", { cache: "no-store" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data.error || "Failed to load organizations");
      organizations = Array.isArray(data.organizations) ? data.organizations : [];
      const target = organizations.some((org) => org.id === preferredId)
        ? preferredId
        : organizations[0]?.id || "";
      selectedOrgId = target;
      pageError = "";
      if (target) {
        await loadKeys(target);
      } else {
        keys = [];
        loadingKeys = false;
      }
    } catch (error) {
      pageError = error instanceof Error ? error.message : "Failed to load organizations";
    } finally {
      loadingOrgs = false;
    }
  }

  function selectOrg(id) {
    if (id === selectedOrgId) return;
    selectedOrgId = id;
    keys = [];
    visibleKeys = new Set();
    pageError = "";
    loadKeys(id);
  }

  function openCreateOrg() {
    editingOrgId = null;
    orgName = "";
    orgNote = "";
    orgActive = true;
    orgError = "";
    orgModalOpen = true;
  }

  function openEditOrg() {
    if (!selectedOrg) return;
    editingOrgId = selectedOrg.id;
    orgName = selectedOrg.name || "";
    orgNote = selectedOrg.note || "";
    orgActive = selectedOrg.isActive !== false;
    orgError = "";
    orgModalOpen = true;
  }

  async function saveOrg() {
    if (orgSaving || !orgName.trim()) return;
    orgSaving = true;
    orgError = "";
    try {
      const isEdit = Boolean(editingOrgId);
      const res = await fetch(
        isEdit
          ? `/api/organizations/${encodeURIComponent(editingOrgId)}`
          : "/api/organizations",
        {
          method: isEdit ? "PUT" : "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name: orgName.trim(),
            note: orgNote.trim() || null,
            ...(isEdit ? { isActive: orgActive } : {}),
          }),
        }
      );
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        orgError = data.error || "Failed to save organization";
        return;
      }
      const savedId = data.organization?.id || editingOrgId || selectedOrgId;
      orgModalOpen = false;
      await loadOrganizations(savedId);
    } catch {
      orgError = "Failed to save organization";
    } finally {
      orgSaving = false;
    }
  }

  async function toggleOrgActive(isActive) {
    if (!selectedOrg) return;
    pageError = "";
    try {
      const res = await fetch(
        `/api/organizations/${encodeURIComponent(selectedOrg.id)}`,
        {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ isActive }),
        }
      );
      const data = await res.json().catch(() => ({}));
      if (res.ok && data.organization) {
        organizations = organizations.map((org) =>
          org.id === selectedOrg.id ? data.organization : org
        );
      } else {
        pageError = data.error || "Failed to update organization";
      }
    } catch {
      pageError = "Failed to update organization";
    }
  }

  function askDeleteOrg() {
    if (!selectedOrg) return;
    const org = selectedOrg;
    confirmState = {
      title: "Delete Organization",
      message: `Delete organization "${org.name}"? Its API keys will stay but become unassigned.`,
      confirmText: "Delete",
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(
            `/api/organizations/${encodeURIComponent(org.id)}`,
            { method: "DELETE" }
          );
          if (res.ok) {
            selectedOrgId = "";
            keys = [];
            await loadOrganizations("");
          } else {
            const data = await res.json().catch(() => ({}));
            pageError = data.error || "Failed to delete organization";
          }
        } catch {
          pageError = "Failed to delete organization";
        }
      },
    };
  }

  function openCreateKey() {
    if (!selectedOrg) return;
    editingKey = null;
    keyName = "";
    keyNote = "";
    keyOrgId = selectedOrg.id;
    keyLimits = limitFormFromKey(null);
    keyError = "";
    keyModalOpen = true;
  }

  function openEditKey(key) {
    editingKey = key;
    keyName = key.name || "";
    keyNote = key.note || "";
    keyOrgId = key.organizationId || "";
    keyLimits = limitFormFromKey(key);
    keyError = "";
    keyModalOpen = true;
  }

  async function saveKey() {
    if (keySaving || !keyName.trim() || !selectedOrg) return;
    const invalid = limitFormError(keyLimits);
    if (invalid) {
      keyError = invalid;
      return;
    }
    keySaving = true;
    keyError = "";
    try {
      const isEdit = Boolean(editingKey);
      const patch = {
        name: keyName.trim(),
        ...limitPayloadFromForm(keyLimits),
        ...(isEdit ? { note: keyNote.trim() || null } : {}),
      };
      if (isEdit && keyOrgId !== (editingKey.organizationId || "")) {
        patch.organizationId = keyOrgId || null;
      }
      const res = await fetch(
        isEdit
          ? `/api/keys/${encodeURIComponent(editingKey.id)}`
          : keyOrgId
            ? `/api/organizations/${encodeURIComponent(keyOrgId)}/keys`
            : "/api/keys",
        {
          method: isEdit ? "PUT" : "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(patch),
        }
      );
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        keyError = data.error || "Failed to save API key";
        return;
      }
      keyModalOpen = false;
      if (keyOrgId && keyOrgId !== selectedOrgId) {
        selectedOrgId = keyOrgId;
        await loadOrganizations(keyOrgId);
      } else {
        await loadKeys(selectedOrgId);
      }
    } catch {
      keyError = "Failed to save API key";
    } finally {
      keySaving = false;
    }
  }

  async function toggleKey(id, isActive) {
    try {
      const res = await fetch(`/api/keys/${encodeURIComponent(id)}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ isActive }),
      });
      if (res.ok) {
        keys = keys.map((key) => (key.id === id ? { ...key, isActive } : key));
      } else {
        const data = await res.json().catch(() => ({}));
        pageError = data.error || "Failed to update API key";
      }
    } catch {
      pageError = "Failed to update API key";
    }
  }

  function askDeleteKey(key) {
    confirmState = {
      title: "Delete API Key",
      message: `Delete API key "${key.name || "Unnamed"}"?`,
      confirmText: "Delete",
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(`/api/keys/${encodeURIComponent(key.id)}`, {
            method: "DELETE",
          });
          if (res.ok) {
            keys = keys.filter((item) => item.id !== key.id);
            const next = new Set(visibleKeys);
            next.delete(key.id);
            visibleKeys = next;
          } else {
            const data = await res.json().catch(() => ({}));
            pageError = data.error || "Failed to delete API key";
          }
        } catch {
          pageError = "Failed to delete API key";
        }
      },
    };
  }

  function maskKey(fullKey) {
    if (!fullKey || fullKey.length <= 10) return fullKey || "";
    return fullKey.slice(0, 6) + "•".repeat(fullKey.length - 10) + fullKey.slice(-4);
  }

  function toggleKeyVisibility(keyId) {
    const next = new Set(visibleKeys);
    if (next.has(keyId)) next.delete(keyId);
    else next.add(keyId);
    visibleKeys = next;
  }

  onMount(() => {
    loadOrganizations();
  });
</script>

{#snippet orgFooter()}
  <Button variant="ghost" onClick={() => (orgModalOpen = false)} disabled={orgSaving}>
    Cancel
  </Button>
  <Button onClick={saveOrg} loading={orgSaving} disabled={!orgName.trim()}>
    {editingOrgId ? "Save" : "Create"}
  </Button>
{/snippet}

{#snippet keyFooter()}
  <Button variant="ghost" onClick={() => (keyModalOpen = false)} disabled={keySaving}>
    Cancel
  </Button>
  <Button onClick={saveKey} loading={keySaving} disabled={!keyName.trim()}>
    {editingKey ? "Save" : "Create"}
  </Button>
{/snippet}

<div class="mx-auto max-w-6xl space-y-6">
  <div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
    <div>
      <h1 class="flex items-center gap-2 text-2xl font-bold text-text-main">
        <span class="material-symbols-outlined text-primary">groups</span>
        Organizations
      </h1>
      <p class="mt-1 text-sm text-text-muted">
        Group API keys under organizations. Disabling an organization blocks all of its keys.
      </p>
    </div>
    <Button icon="add" onClick={openCreateOrg}>New Organization</Button>
  </div>

  {#if pageError}
    <p
      role="alert"
      class="rounded-[14px] border border-red-500/30 bg-red-500/10 px-4 py-3 text-sm text-red-600 dark:text-red-400"
    >
      {pageError}
    </p>
  {/if}

  <div class="grid items-start gap-6 lg:grid-cols-[320px_minmax(0,1fr)]">
    <Card padding="sm">
      <h2 class="px-2 pb-3 text-sm font-semibold text-text-main">All organizations</h2>
      {#if loadingOrgs}
        <div class="flex flex-col gap-2 p-1">
          {#each [1, 2, 3] as row (row)}
            <div class="h-14 animate-pulse rounded-[14px] bg-surface-2"></div>
          {/each}
        </div>
      {:else if organizations.length === 0}
        <div class="px-2 py-8 text-center">
          <p class="text-sm font-medium text-text-main">No organizations yet</p>
          <p class="mt-1 text-xs text-text-muted">
            Create one to group API keys and control access together.
          </p>
        </div>
      {:else}
        <div class="flex flex-col gap-1">
          {#each organizations as org (org.id)}
            <button
              type="button"
              onclick={() => selectOrg(org.id)}
              class={`flex w-full cursor-pointer items-start justify-between gap-2 rounded-[14px] border px-3 py-2.5 text-left transition-colors ${
                org.id === selectedOrgId
                  ? "border-brand-500/40 bg-brand-500/10"
                  : "border-transparent hover:bg-surface-2"
              }`}
            >
              <span class="min-w-0">
                <span class="block truncate text-sm font-semibold text-text-main">{org.name}</span>
                {#if org.note}
                  <span class="mt-0.5 block truncate text-xs text-text-muted">{org.note}</span>
                {/if}
              </span>
              <Badge variant={org.isActive === false ? "error" : "success"} size="sm">
                {org.isActive === false ? "Disabled" : "Active"}
              </Badge>
            </button>
          {/each}
        </div>
      {/if}
    </Card>

    {#if !selectedOrg}
      <Card padding="lg">
        <div class="flex flex-col items-center py-10 text-center">
          <div class="mb-4 inline-flex size-14 items-center justify-center rounded-full bg-primary/10 text-primary">
            <span class="material-symbols-outlined text-[28px]">groups</span>
          </div>
          <p class="font-medium text-text-main">Select an organization</p>
          <p class="mt-1 text-sm text-text-muted">
            Choose an organization to manage its API keys, or create a new one.
          </p>
        </div>
      </Card>
    {:else}
      <div class="flex min-w-0 flex-col gap-6">
        <Card padding="md">
          <div class="flex flex-col gap-4 sm:flex-row sm:items-start sm:justify-between">
            <div class="min-w-0">
              <div class="flex flex-wrap items-center gap-2">
                <h2 class="truncate text-xl font-semibold text-text-main">{selectedOrg.name}</h2>
                <Badge variant={selectedOrg.isActive === false ? "error" : "success"} size="sm">
                  {selectedOrg.isActive === false ? "Disabled" : "Active"}
                </Badge>
              </div>
              {#if selectedOrg.note}
                <p class="mt-2 whitespace-pre-wrap text-sm text-text-muted">{selectedOrg.note}</p>
              {/if}
              {#if selectedOrg.isActive === false}
                <p class="mt-2 text-xs text-amber-600 dark:text-amber-400">
                  API keys in this organization are rejected while it is disabled.
                </p>
              {/if}
            </div>
            <div class="flex shrink-0 items-center gap-2">
              <Button variant="outline" size="sm" icon="edit" onClick={openEditOrg}>Edit</Button>
              <Button variant="danger" size="sm" icon="delete" onClick={askDeleteOrg}>Delete</Button>
            </div>
          </div>
          <div class="mt-4 flex items-center justify-between gap-3 border-t border-border pt-4">
            <div>
              <p class="text-sm font-medium text-text-main">Organization active</p>
              <p class="text-xs text-text-muted">
                Disable to block all API keys in this organization without deleting them.
              </p>
            </div>
            <Toggle
              checked={selectedOrg.isActive !== false}
              onChange={(checked) => toggleOrgActive(checked)}
            />
          </div>
        </Card>

        <Card padding="md">
          <div class="mb-4 flex items-center justify-between gap-3">
            <h2 class="flex items-center gap-2 text-lg font-semibold text-text-main">
              <span class="material-symbols-outlined text-primary">vpn_key</span>
              API Keys
              {#if !loadingKeys}
                <span class="text-sm font-normal text-text-muted">({keys.length})</span>
              {/if}
            </h2>
            <Button size="sm" icon="add" onClick={openCreateKey}>Create Key</Button>
          </div>

          {#if loadingKeys}
            <p class="py-8 text-center text-sm text-text-muted">Loading keys...</p>
          {:else if keys.length === 0}
            <div class="py-10 text-center">
              <div class="mb-4 inline-flex size-14 items-center justify-center rounded-full bg-primary/10 text-primary">
                <span class="material-symbols-outlined text-[28px]">vpn_key</span>
              </div>
              <p class="mb-1 font-medium text-text-main">No API keys yet</p>
              <p class="mb-4 text-sm text-text-muted">
                Create a key scoped to this organization.
              </p>
              <Button icon="add" onClick={openCreateKey}>Create Key</Button>
            </div>
          {:else}
            <div class="flex flex-col">
              {#each keys as key (key.id)}
                <div
                  class={`group grid grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-2 border-b border-black/[0.03] py-3.5 last:border-b-0 dark:border-white/[0.03] ${
                    key.isActive === false ? "opacity-60" : ""
                  }`}
                >
                  <div class="min-w-0">
                    <div class="flex min-w-0 flex-wrap items-center gap-2">
                      <p class="truncate text-sm font-medium text-text-main">{key.name}</p>
                      {#if key.isActive === false}
                        <span class="rounded-full bg-orange-500/10 px-2 py-0.5 text-[10px] font-medium text-orange-600 dark:text-orange-400">
                          Paused
                        </span>
                      {/if}
                      <KeyLimitBadge status={key.limitStatus} />
                    </div>
                    <div class="mt-1 flex min-w-0 flex-wrap items-center gap-1.5">
                      <code class="min-w-0 break-all font-mono text-xs text-text-muted">
                        {visibleKeys.has(key.id) ? key.key : maskKey(key.key)}
                      </code>
                      <div class="flex shrink-0 items-center">
                        <button
                          type="button"
                          aria-label={visibleKeys.has(key.id) ? "Hide key" : "Show key"}
                          onclick={() => toggleKeyVisibility(key.id)}
                          class="flex size-7 cursor-pointer items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
                          title={visibleKeys.has(key.id) ? "Hide key" : "Show key"}
                        >
                          <span class="material-symbols-outlined text-[16px]">
                            {visibleKeys.has(key.id) ? "visibility_off" : "visibility"}
                          </span>
                        </button>
                        <button
                          type="button"
                          aria-label="Copy API key"
                          onclick={() => clip.copy(key.key, key.id)}
                          class="flex size-7 cursor-pointer items-center justify-center rounded-full text-text-muted transition-colors hover:bg-black/5 hover:text-primary dark:hover:bg-white/5"
                        >
                          <span class="material-symbols-outlined text-[16px]">
                            {clip.copied === key.id ? "check" : "content_copy"}
                          </span>
                        </button>
                      </div>
                    </div>
                    {#if key.note}
                      <p class="mt-1.5 truncate text-xs text-text-muted" title={key.note}>{key.note}</p>
                    {/if}
                  </div>
                  <div class="flex items-center gap-1.5">
                    <button
                      type="button"
                      aria-label={`Edit API key ${key.name}`}
                      onclick={() => openEditKey(key)}
                      title="Edit key"
                      class="flex size-8 cursor-pointer items-center justify-center rounded-full text-text-muted opacity-100 transition-all hover:bg-black/5 hover:text-primary sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100 dark:hover:bg-white/5"
                    >
                      <span class="material-symbols-outlined text-[18px]">edit</span>
                    </button>
                    <Toggle
                      size="sm"
                      checked={key.isActive ?? true}
                      onChange={(checked) => toggleKey(key.id, checked)}
                      title={key.isActive === false ? "Resume key" : "Pause key"}
                    />
                    <button
                      type="button"
                      aria-label={`Delete API key ${key.name}`}
                      onclick={() => askDeleteKey(key)}
                      class="flex size-8 cursor-pointer items-center justify-center rounded-full text-red-500 opacity-100 transition-all hover:bg-red-500/10 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100"
                    >
                      <span class="material-symbols-outlined text-[18px]">delete</span>
                    </button>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </Card>
      </div>
    {/if}
  </div>

  <Modal
    isOpen={orgModalOpen}
    title={editingOrgId ? "Edit Organization" : "New Organization"}
    onClose={() => !orgSaving && (orgModalOpen = false)}
    footer={orgFooter}
  >
    <fieldset disabled={orgSaving} class="flex flex-col gap-4">
      <Input
        label="Name"
        value={orgName}
        onChange={(e) => {
          orgName = e.target.value;
          orgError = "";
        }}
        placeholder="Acme Corp"
        maxlength={ORG_NAME_MAX_LENGTH}
        required
      />
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between">
          <label for="org-note" class="text-sm font-medium text-text-main">Note</label>
          <span class="text-xs text-text-muted">{orgNote.length}/{ORG_NOTE_MAX_LENGTH}</span>
        </div>
        <textarea
          id="org-note"
          rows={3}
          value={orgNote}
          oninput={(e) => (orgNote = e.currentTarget.value)}
          placeholder="Optional description"
          maxlength={ORG_NOTE_MAX_LENGTH}
          class="w-full resize-y rounded-[14px] lg-inset px-3.5 py-2.5 text-base text-text-main placeholder-text-muted/70 sm:text-sm"
        ></textarea>
      </div>
      {#if editingOrgId}
        <div class="flex items-center justify-between gap-3">
          <div>
            <p class="text-sm font-medium text-text-main">Active</p>
            <p class="text-xs text-text-muted">Inactive organizations block all their API keys.</p>
          </div>
          <Toggle checked={orgActive} onChange={(checked) => (orgActive = checked)} />
        </div>
      {/if}
      {#if orgError}
        <p role="alert" class="text-sm text-danger">{orgError}</p>
      {/if}
    </fieldset>
  </Modal>

  <Modal
    isOpen={keyModalOpen}
    title={editingKey ? "Edit API Key" : "Create Organization API Key"}
    size="xl"
    onClose={() => !keySaving && (keyModalOpen = false)}
    footer={keyFooter}
  >
    <fieldset disabled={keySaving} class="flex flex-col gap-4">
      <Input
        label="Key Name"
        value={keyName}
        onChange={(e) => {
          keyName = e.target.value;
          keyError = "";
        }}
        placeholder="Production Key"
        maxlength={API_KEY_NAME_MAX_LENGTH}
        required
      />
      <div class="flex flex-col gap-1.5">
        <label for="org-key-org" class="text-sm font-medium text-text-main">Organization</label>
        <select
          id="org-key-org"
          value={keyOrgId}
          onchange={(e) => {
            keyOrgId = e.currentTarget.value;
            keyError = "";
          }}
          class="w-full py-2.5 px-3.5 text-sm text-text-main lg-inset rounded-[14px] focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40"
        >
          <option value="">No organization</option>
          {#each organizations as org (org.id)}
            <option value={org.id}>{org.name}</option>
          {/each}
        </select>
      </div>
      <KeyLimitFields
        idPrefix="org-key"
        value={keyLimits}
        onChange={(v) => {
          keyLimits = v;
          keyError = "";
        }}
      />
      {#if editingKey}
        <div class="flex flex-col gap-1.5">
          <div class="flex items-center justify-between">
            <label for="org-key-note" class="text-sm font-medium text-text-main">Note</label>
            <span class="text-xs text-text-muted">{keyNote.length}/{API_KEY_NOTE_MAX_LENGTH}</span>
          </div>
          <textarea
            id="org-key-note"
            rows={2}
            value={keyNote}
            oninput={(e) => (keyNote = e.currentTarget.value)}
            placeholder="What is this key used for?"
            maxlength={API_KEY_NOTE_MAX_LENGTH}
            class="w-full resize-y rounded-[14px] lg-inset px-3.5 py-2.5 text-base text-text-main placeholder-text-muted/70 sm:text-sm"
          ></textarea>
        </div>
      {:else}
        <p class="text-xs text-text-muted">
          New keys allow all models. To restrict models, open Endpoint &amp; Key after creating this key.
        </p>
      {/if}
      {#if keyError}
        <p role="alert" class="text-sm text-danger">{keyError}</p>
      {/if}
    </fieldset>
  </Modal>

  <ConfirmModal
    isOpen={!!confirmState}
    onClose={() => (confirmState = null)}
    onConfirm={confirmState?.onConfirm}
    title={confirmState?.title || "Confirm"}
    message={confirmState?.message}
    confirmText={confirmState?.confirmText || "Confirm"}
    variant="danger"
  />
</div>
