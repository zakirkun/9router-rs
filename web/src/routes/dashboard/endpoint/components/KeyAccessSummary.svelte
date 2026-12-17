<script>
  let { access, onEdit } = $props();

  let count = $derived(access?.allow?.length || 0);
  let denied = $derived(access?.restricted && count === 0);
</script>

<button
  type="button"
  class={`text-xs hover:underline ${denied ? "font-medium text-danger" : "text-text-muted hover:text-text-main"}`}
  onclick={onEdit}
  title={count ? access.allow.join(", ") : "Edit model access"}
>
  {!access?.restricted ? "All models" : denied ? "No models allowed" : `Selected only · ${count}`}
</button>
