<script>
  import { cn } from "$lib/shared/utils/cn";

  let counter = 0;

  let {
    label = undefined,
    type = "text",
    placeholder = undefined,
    value = $bindable(""),
    onChange = undefined,
    oninput = undefined,
    onchange = undefined,
    error = undefined,
    hint = undefined,
    icon = undefined,
    disabled = false,
    required = false,
    class: className = undefined,
    className: classNameProp = undefined,
    inputClassName = undefined,
    id: providedId = undefined,
    ...inputProps
  } = $props();

  const generatedId = `lg-input-${++counter}-${Math.random().toString(36).slice(2, 7)}`;
  let inputEl = $state(null);

  const inputId = $derived(providedId || generatedId);
  const errorId = $derived(`${inputId}-error`);
  const hintId = $derived(`${inputId}-hint`);
  const describedBy = $derived(
    [error ? errorId : null, hint && !error ? hintId : null, inputProps["aria-describedby"]]
      .filter(Boolean)
      .join(" ") || undefined
  );
  const canClear = $derived(
    !disabled &&
      !inputProps.readOnly &&
      !inputProps.readonly &&
      (typeof onChange === "function" || typeof oninput === "function") &&
      value !== undefined &&
      value !== null &&
      String(value).length > 0
  );

  function handleInput(e) {
    value = e.target.value;
    onChange?.(e);
    oninput?.(e);
  }

  function handleClear() {
    value = "";
    onChange?.({ target: { value: "" } });
    oninput?.({ target: { value: "" } });
    inputEl?.focus();
  }
</script>

<div class={cn("flex flex-col gap-1.5", className, classNameProp)}>
  {#if label}
    <label for={inputId} class="text-sm font-medium text-text-main">
      {label}
      {#if required}
        <span class="text-red-500 ml-1">*</span>
      {/if}
    </label>
  {/if}
  <div class="relative">
    {#if icon}
      <div class="absolute inset-y-0 left-0 flex items-center pl-3 pointer-events-none text-text-muted">
        <span class="material-symbols-outlined text-[20px]">{icon}</span>
      </div>
    {/if}
    <input
      {...inputProps}
      bind:this={inputEl}
      id={inputId}
      {type}
      {placeholder}
      value={value ?? ""}
      oninput={handleInput}
      {onchange}
      {disabled}
      {required}
      aria-required={required || undefined}
      aria-invalid={error ? true : undefined}
      aria-describedby={describedBy}
      aria-errormessage={error ? errorId : undefined}
      class={cn(
        "w-full py-2.5 px-3.5 text-sm text-text-main rounded-[14px] lg-inset",
        "placeholder-text-muted/70",
        "focus:outline-none focus:ring-2 focus:ring-brand-500/25 focus:border-brand-500/40 focus:bg-white/55 dark:focus:bg-white/8",
        "transition-all duration-200 ease-out disabled:opacity-50 disabled:cursor-not-allowed",
        "text-[16px] sm:text-sm",
        icon && "pl-10",
        canClear && "pr-10",
        error && "ring-1 ring-red-500 focus:ring-2 focus:ring-red-500/40 border-red-500/40",
        inputClassName
      )}
    />
    {#if canClear}
      <button
        type="button"
        tabindex="-1"
        aria-label="Clear"
        onclick={handleClear}
        class="absolute inset-y-0 right-0 flex items-center pr-3 text-text-muted transition-colors hover:text-text-main"
      >
        <span aria-hidden="true" class="material-symbols-outlined text-[18px]">close</span>
      </button>
    {/if}
  </div>
  {#if error}
    <p id={errorId} role="alert" class="text-xs text-red-500 flex items-center gap-1">
      <span aria-hidden="true" class="material-symbols-outlined text-[14px]">error</span>
      {error}
    </p>
  {/if}
  {#if hint && !error}
    <p id={hintId} class="text-xs text-text-muted">
      {#if typeof hint === "function"}
        {@render hint()}
      {:else}
        {hint}
      {/if}
    </p>
  {/if}
</div>
