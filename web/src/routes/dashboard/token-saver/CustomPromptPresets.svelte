<script>
  import { Button, Input, Modal, Select, Toggle, ConfirmModal } from "$lib/shared/components";
  import { portal } from "$lib/shared/utils/portal";

  const EMPTY_PRESET = { name: "", system: "", pairs: [] };
  const PROMPT_FIELD = "w-full rounded-lg border border-border bg-transparent p-2.5 text-sm focus:border-primary focus:outline-none";

  let { settings, onChange } = $props();

  let draft = $state(null);
  let saving = $state(false);
  let error = $state("");
  let confirmDelete = $state(false);
  let actionsOpen = $state(false);

  const enabled = $derived(settings?.enabled);
  const presets = $derived(settings?.presets || []);
  const active = $derived(settings?.active);
  const selected = $derived(presets.find((p) => p.name === active));
  const editor = $derived(draft || EMPTY_PRESET);

  function closeEditor() {
    if (saving) return;
    actionsOpen = false;
    draft = null;
    error = "";
  }

  async function persist(patch) {
    saving = true;
    error = "";
    try {
      const response = await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      });
      const data = await response.json();
      if (!response.ok) throw new Error(data.error || "Could not save preset");
      onChange?.({ enabled: data.customPromptEnabled, ...data.customPromptConfig });
      if (patch.customPromptConfig) draft = null;
    } catch (err) {
      error = err.message || "Could not save preset";
    } finally {
      saving = false;
    }
  }

  function saveConfig(name, list) {
    return persist({ customPromptConfig: { active: name, presets: list } });
  }

  function edit(changes) {
    error = "";
    draft = { originalName: active, ...editor, ...changes };
  }

  function savePreset(event) {
    event.preventDefault();
    if (!draft || saving) return;
    const { originalName, system, pairs } = draft;
    const name = draft.name.trim();
    if (!name) {
      error = "Enter a preset name";
      return;
    }
    if (presets.some((p) => p.name !== originalName && p.name.toLowerCase() === name.toLowerCase())) {
      error = "Preset names must be unique";
      return;
    }
    if (pairs.some((pair) => !pair.user.trim() || !pair.assistant.trim())) {
      error = "Complete both messages in each pair";
      return;
    }
    const preset = { name, system, pairs };
    saveConfig(
      name,
      originalName
        ? presets.map((p) => (p.name === originalName ? preset : p))
        : [...presets, preset]
    );
  }

  function movePair(index, offset) {
    const pairs = [...editor.pairs];
    const target = index + offset;
    [pairs[index], pairs[target]] = [pairs[target], pairs[index]];
    edit({ pairs });
  }
</script>

<section class="pt-4 mt-4 border-t border-border space-y-3">
  <div class="flex items-center justify-between gap-4">
    <div class="min-w-0 flex-1">
      <p class="font-medium">Custom prompt presets</p>
      <p class="text-sm text-text-muted">Add a system prompt and example conversations before the original messages.</p>
    </div>
    <Toggle checked={enabled} disabled={saving} onChange={(value) => persist({ customPromptEnabled: value })} />
  </div>
  {#if enabled}
    <div class="flex flex-wrap items-center gap-2">
      {#if selected}
        <div class="flex min-w-0 basis-full items-center gap-3 sm:flex-1">
          <label for="active-prompt-preset" class="shrink-0 text-sm text-text-muted">Active preset</label>
          <Select
            id="active-prompt-preset"
            data-i18n-skip="true"
            className="min-w-0 flex-1"
            selectClassName="truncate"
            value={active}
            options={presets.map((p) => ({ value: p.name, label: p.name }))}
            disabled={saving}
            onChange={(e) => saveConfig(e.target.value, presets)}
          />
        </div>
        <Button size="sm" variant="secondary" icon="edit" disabled={saving} onClick={() => edit(selected)}>
          Edit
        </Button>
      {:else}
        <span class="text-sm text-text-muted">No presets yet</span>
      {/if}
      <Button
        size="sm"
        icon="add"
        disabled={saving}
        className="ml-auto"
        onClick={() => edit({ ...EMPTY_PRESET, originalName: "" })}
      >
        New preset
      </Button>
    </div>
  {/if}
  {#if !draft && error}
    <p role="alert" class="text-sm text-red-500">{error}</p>
  {/if}
  {#if draft}
    <div use:portal>
      {#if confirmDelete}
        <ConfirmModal
          isOpen
          title="Delete preset"
          confirmText="Delete"
          loading={saving}
          message="Delete this preset and all its message pairs? The first remaining preset will become active."
          onClose={() => {
            if (!saving) confirmDelete = false;
          }}
          onConfirm={async () => {
            const remaining = presets.filter((p) => p.name !== active);
            await saveConfig(remaining[0]?.name || "", remaining);
            confirmDelete = false;
          }}
        />
      {:else}
        <Modal
          isOpen
          size="xl"
          title={draft.originalName ? "Edit preset" : "New preset"}
          onClose={closeEditor}
          closeOnOverlay={false}
        >
          {#snippet footer()}
            <div class="flex w-full flex-wrap items-center justify-end gap-2">
              {#if error}
                <p role="alert" class="w-full text-sm text-red-500">{error}</p>
              {/if}
              {#if draft.originalName}
                <!-- svelte-ignore a11y_no_static_element_interactions -->
                <div
                  class="relative mr-auto"
                  onfocusout={(e) => {
                    if (!e.currentTarget.contains(e.relatedTarget)) actionsOpen = false;
                  }}
                  onkeydown={(e) => {
                    if (e.key !== "Escape" || !actionsOpen) return;
                    e.stopPropagation();
                    actionsOpen = false;
                    e.currentTarget.querySelector("button")?.focus();
                  }}
                >
                  <Button
                    size="sm"
                    variant="ghost"
                    icon="more_horiz"
                    disabled={saving}
                    aria-label="Actions"
                    title="Actions"
                    aria-expanded={actionsOpen}
                    onClick={(e) => {
                      e.currentTarget.focus();
                      actionsOpen = !actionsOpen;
                    }}
                  />
                  {#if actionsOpen}
                    <!-- svelte-ignore a11y_no_static_element_interactions -->
                    <div
                      class="lg-menu absolute bottom-full left-0 z-10 mb-2 min-w-44 rounded-xl p-1.5"
                      onmousedown={(e) => e.preventDefault()}
                    >
                      <Button
                        fullWidth
                        variant="ghost"
                        className="justify-start"
                        icon="content_copy"
                        onClick={() => {
                          actionsOpen = false;
                          edit({ name: `${active} (2)`, originalName: "" });
                        }}
                      >
                        Duplicate
                      </Button>
                      <Button
                        fullWidth
                        variant="ghost"
                        className="justify-start text-red-500 hover:text-red-500"
                        icon="delete"
                        onClick={() => {
                          actionsOpen = false;
                          confirmDelete = true;
                        }}
                      >
                        Delete preset
                      </Button>
                    </div>
                  {/if}
                </div>
              {/if}
              <Button size="sm" variant="ghost" onClick={closeEditor} disabled={saving}>Cancel</Button>
              <Button type="submit" form="prompt-preset-form" size="sm" loading={saving}>
                {draft.originalName ? "Save" : "Save and activate"}
              </Button>
            </div>
          {/snippet}

          <form id="prompt-preset-form" onsubmit={savePreset}>
            <fieldset class="space-y-3 min-w-0" disabled={saving}>
              <Input label="Preset name" value={editor.name} required onChange={(e) => edit({ name: e.target.value })} />
              <label class="block space-y-1.5">
                <span class="text-sm font-medium">System prompt (optional)</span>
                <textarea
                  id="custom-prompt"
                  rows={3}
                  class={PROMPT_FIELD}
                  value={editor.system}
                  placeholder="e.g. Prefer editing existing files over creating new ones."
                  oninput={(e) => edit({ system: e.target.value })}
                ></textarea>
              </label>
              {#each editor.pairs as pair, index (index)}
                <fieldset class="min-w-0 rounded-lg border border-border px-3 pb-2">
                  <div class="flex items-center justify-between py-1.5">
                    <span class="text-xs font-medium text-text-muted"><span>Pair</span> {index + 1}</span>
                    <div class="flex gap-1">
                      <Button
                        variant="ghost"
                        size="xs"
                        icon="arrow_upward"
                        aria-label="Move up"
                        title="Move up"
                        disabled={index === 0}
                        onClick={() => movePair(index, -1)}
                      />
                      <Button
                        variant="ghost"
                        size="xs"
                        icon="arrow_downward"
                        aria-label="Move down"
                        title="Move down"
                        disabled={index === editor.pairs.length - 1}
                        onClick={() => movePair(index, 1)}
                      />
                      <Button
                        variant="ghost"
                        size="xs"
                        icon="close"
                        aria-label="Remove pair"
                        title="Remove pair"
                        onClick={() => edit({ pairs: editor.pairs.filter((_, i) => i !== index) })}
                      />
                    </div>
                  </div>
                  <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
                    {#each [["user", "User"], ["assistant", "Assistant"]] as [field, label] (field)}
                      <label class="space-y-1 text-sm font-medium">
                        <span>{label}</span>
                        <textarea
                          class={`${PROMPT_FIELD} font-normal`}
                          rows={3}
                          value={pair[field]}
                          required
                          oninput={(e) =>
                            edit({
                              pairs: editor.pairs.map((p, i) => (i === index ? { ...p, [field]: e.target.value } : p)),
                            })
                          }
                        ></textarea>
                      </label>
                    {/each}
                  </div>
                </fieldset>
              {/each}
              <Button
                size="sm"
                variant="secondary"
                icon="add"
                onClick={() => edit({ pairs: [...editor.pairs, { user: "", assistant: "" }] })}
              >
                Add pair
              </Button>
            </fieldset>
          </form>
          <p class="mt-3 text-xs text-text-muted">The active preset is sent to AI providers. Do not include secrets.</p>
        </Modal>
      {/if}
    </div>
  {/if}
</section>
