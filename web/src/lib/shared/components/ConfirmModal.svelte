<script>
  import Modal from "./Modal.svelte";
  import Button from "./Button.svelte";

  let {
    isOpen = false,
    onClose = undefined,
    onConfirm = undefined,
    title = "Confirm",
    message = "",
    confirmText = "Confirm",
    cancelText = "Cancel",
    variant = "danger",
    loading = false,
  } = $props();
</script>

<Modal {isOpen} {onClose} {title} size="sm">
  {#snippet footer()}
    <Button variant="ghost" onClick={onClose} disabled={loading}>
      {cancelText}
    </Button>
    <Button {variant} onClick={onConfirm} {loading}>
      {confirmText}
    </Button>
  {/snippet}
  <p class="text-text-muted">{message}</p>
</Modal>
