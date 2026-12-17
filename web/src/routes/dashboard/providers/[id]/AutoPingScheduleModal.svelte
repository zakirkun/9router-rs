<script>
  import { untrack } from "svelte";
  import { Button, Input, Modal } from "$lib/shared/components";
  import { cn } from "$lib/shared/utils/cn";
  import {
    PING_SCHEDULE_DEFAULTS,
    getLocalTimezone,
    getScheduleSlotLabels,
    maxSlotsPerDay,
    parseAnchor,
  } from "$lib/shared/services/quotaPingSchedule";

  const MODE_OPTIONS = [
    { value: "off", label: "Off", icon: "block" },
    { value: "reset", label: "On reset", icon: "bolt" },
    { value: "schedule", label: "Schedule", icon: "schedule" },
  ];

  function toFormState(schedule, reactive) {
    return {
      mode: schedule?.enabled === true ? "schedule" : reactive === true ? "reset" : "off",
      anchor: schedule?.anchor || PING_SCHEDULE_DEFAULTS.anchor,
      timezone: getLocalTimezone(),
      windowHours: String(schedule?.windowHours ?? PING_SCHEDULE_DEFAULTS.windowHours),
      slotsPerDay: String(schedule?.slotsPerDay ?? PING_SCHEDULE_DEFAULTS.slotsPerDay),
    };
  }

  let { isOpen = false, onClose, onSave, connection = null, reactive = false, schedule = null } = $props();

  let form = $state(toFormState(null, false));

  $effect(() => {
    if (isOpen) {
      const s = schedule;
      const r = reactive;
      untrack(() => {
        form = toFormState(s, r);
      });
    }
  });

  let windowHours = $derived(Number(form.windowHours));
  let slotsPerDay = $derived(Number(form.slotsPerDay));
  let anchorValid = $derived(Boolean(parseAnchor(form.anchor)));
  let windowValid = $derived(Number.isFinite(windowHours) && windowHours >= 0.5 && windowHours <= 24);
  let slotsMax = $derived(windowValid ? maxSlotsPerDay(windowHours) : 24);
  let slotsValid = $derived(Number.isInteger(slotsPerDay) && slotsPerDay >= 1 && slotsPerDay <= slotsMax);
  let canSaveSchedule = $derived(anchorValid && windowValid && slotsValid);
  let canSave = $derived(form.mode !== "schedule" || canSaveSchedule);

  let previewSlots = $derived(
    canSaveSchedule
      ? getScheduleSlotLabels({ enabled: true, ...form, windowHours, slotsPerDay })
      : []
  );

  let coverageEnd = $derived.by(() => {
    if (!previewSlots.length || !windowValid) return "";
    const { hour, minute } = parseAnchor(form.anchor);
    const total = Math.round(hour * 60 + minute + slotsPerDay * windowHours * 60) % 1440;
    return `${String(Math.floor(total / 60)).padStart(2, "0")}:${String(total % 60).padStart(2, "0")}`;
  });

  function update(patch) {
    form = { ...form, ...patch };
  }

  function handleSave() {
    if (!canSave) return;
    onSave?.({
      reactive: form.mode === "reset",
      schedule:
        form.mode === "schedule"
          ? {
              enabled: true,
              anchor: form.anchor,
              timezone: form.timezone,
              windowHours,
              slotsPerDay,
            }
          : { enabled: false },
    });
    onClose?.();
  }
</script>

{#snippet modalFooter()}
  <Button variant="secondary" onClick={onClose}>Cancel</Button>
  <Button onClick={handleSave} disabled={!canSave}>Save</Button>
{/snippet}

<Modal
  {isOpen}
  {onClose}
  title="Auto-ping settings"
  size="lg"
  footer={modalFooter}
>
  <div class="flex flex-col gap-4">
    <p class="text-sm text-text-muted">
      Configure automated quota pings{connection?.name ? ` for ${connection.name}` : ""} — pick one mode.
    </p>

    <div class="grid grid-cols-3 gap-1 rounded-[10px] bg-surface-2 p-1">
      {#each MODE_OPTIONS as option (option.value)}
        {@const isSelected = form.mode === option.value}
        <button
          type="button"
          onclick={() => update({ mode: option.value })}
          class={cn(
            "flex h-9 items-center justify-center gap-1.5 rounded-[8px] px-3 text-sm font-medium transition-all",
            isSelected
              ? "bg-surface text-text-main shadow-sm"
              : "text-text-muted hover:text-text-main"
          )}
        >
          <span class="material-symbols-outlined text-[15px] leading-none">
            {option.icon}
          </span>
          <span>{option.label}</span>
        </button>
      {/each}
    </div>

    {#if form.mode === "reset"}
      <p class="text-xs text-text-muted">
        Pings right after the 5h quota window resets, so a new window starts immediately.
      </p>
    {/if}

    {#if form.mode === "schedule"}
      <div class="flex flex-col gap-4">
        <p class="text-xs text-text-muted">
          Pings at fixed local times so the 5h windows align with your workday.
        </p>

        <div class="grid grid-cols-1 gap-4 sm:grid-cols-3">
          <Input
            label="Anchor time"
            type="time"
            value={form.anchor}
            onChange={(e) => update({ anchor: e.target.value })}
            error={anchorValid ? "" : "Use HH:MM"}
            inputClassName="ring-1 ring-black/10 dark:ring-white/15"
          />
          <Input
            label="Window (hours)"
            type="number"
            min="0.5"
            max="24"
            step="0.5"
            value={form.windowHours}
            onChange={(e) => update({ windowHours: e.target.value })}
            error={windowValid ? "" : "0.5 – 24"}
            inputClassName="ring-1 ring-black/10 dark:ring-white/15"
          />
          <Input
            label="Pings per day"
            type="number"
            min="1"
            max={String(slotsMax)}
            step="1"
            value={form.slotsPerDay}
            onChange={(e) => update({ slotsPerDay: e.target.value })}
            error={slotsValid ? "" : `1 – ${slotsMax}`}
            hint={slotsValid ? `Max ${slotsMax}` : ""}
            inputClassName="ring-1 ring-black/10 dark:ring-white/15"
          />
        </div>

        {#if previewSlots.length > 0}
          <div class="rounded-[10px] bg-surface-2 px-3 py-2.5">
            <p class="text-xs font-medium uppercase tracking-wide text-text-muted">
              Daily slots ({form.timezone})
            </p>
            <p class="mt-1 text-sm font-medium text-text-main">{previewSlots.join("  →  ")}</p>
            <p class="mt-1 text-xs text-text-muted">
              Covers {previewSlots[0]} – {coverageEnd}, then pauses until {previewSlots[0]} next day.
            </p>
          </div>
        {/if}
      </div>
    {/if}
  </div>
</Modal>
