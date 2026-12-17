<script>
  import { cn } from "$lib/shared/utils/cn";

  let counter = 0;

  let {
    label = undefined,
    options = [],
    value = $bindable(""),
    onChange = undefined,
    onchange = undefined,
    placeholder = "Select an option",
    error = undefined,
    hint = undefined,
    disabled = false,
    required = false,
    class: className = undefined,
    className: classNameProp = undefined,
    selectClassName = undefined,
    id: providedId = undefined,
    ...selectProps
  } = $props();

  const generatedId = `lg-select-${++counter}-${Math.random().toString(36).slice(2, 7)}`;
  const selectId = $derived(providedId || generatedId);
  const errorId = $derived(`${selectId}-error`);
  const hintId = $derived(`${selectId}-hint`);
  const describedBy = $derived(
    [error ? errorId : null, hint && !error ? hintId : null, selectProps["aria-describedby"]]
      .filter(Boolean)
      .join(" ") || undefined
  );

  function handleChange(e) {
    value = e.target.value;
    onChange?.(e);
    onchange?.(e);
  }
</script>

<div class={cn("flex flex-col gap-1.5", className, classNameProp)}>
  {#if label}
    <label for={selectId} class="text-sm font-medium text-text-main">
      {label}
      {#if required}
        <span class="text-red-500 ml-1">*</span>
      {/if}
    </label>
  {/if}
  <div class="relative">
    <select
      {...selectProps}
      id={selectId}
      value={value ?? ""}
      onchange={handleChange}
      {disabled}
      {required}
      aria-required={required || undefined}
      aria-invalid={error ? true : undefined}
      aria-describedby={describedBy}
      aria-errormessage={error ? errorId : undefined}
      class={cn(
        "w-full py-2.5 px-3.5 pr-10 text-sm text-text-main",
        "lg-inset rounded-[14px] appearance-none",
        "focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 focus:bg-white/55 dark:focus:bg-white/8",
        "transition-all duration-200 disabled:opacity-50 disabled:cursor-not-allowed",
        "text-[16px] sm:text-sm",
        error && "ring-1 ring-red-500 focus:ring-2 focus:ring-red-500/40 border-red-500/40",
        selectClassName
      )}
    >
      <option value="" disabled>
        {placeholder}
      </option>
      {#each options as option (option.value)}
        <option value={option.value}>{option.label}</option>
      {/each}
    </select>
  </div>
  {#if error}
    <p id={errorId} role="alert" class="text-xs text-red-500 flex items-center gap-1">
      <span aria-hidden="true" class="material-symbols-outlined text-[14px]">error</span>
      {error}
    </p>
  {/if}
  {#if hint && !error}
    <p id={hintId} class="text-xs text-text-muted">{hint}</p>
  {/if}
</div>
