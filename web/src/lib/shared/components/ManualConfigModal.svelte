<script>
  import Modal from "./Modal.svelte";
  import Button from "./Button.svelte";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";

  let { isOpen, onClose, title = "Manual Configuration", configs = [] } = $props();

  const { copy } = useCopyToClipboard();
  let copiedIndex = $state(null);

  const copyConfig = (text, index) => {
    copy(text, `manualconfig-${index}`);
    copiedIndex = index;
    setTimeout(() => (copiedIndex = null), 2000);
  };
</script>

<Modal {isOpen} {onClose} {title} size="xl">
  <div class="flex flex-col gap-4">
    {#each configs as config, index (index)}
      <div class="flex flex-col gap-2">
        <div class="flex items-center justify-between">
          <span class="text-sm font-medium text-text-main">{config.filename}</span>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => copyConfig(config.content, index)}
          >
            <span class="material-symbols-outlined text-[14px] mr-1">
              {copiedIndex === index ? "check" : "content_copy"}
            </span>
            {copiedIndex === index ? "Copied!" : "Copy"}
          </Button>
        </div>
        <pre class="px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs overflow-x-auto whitespace-pre-wrap break-all max-h-60 overflow-y-auto border border-border">{config.content}</pre>
      </div>
    {/each}
  </div>
</Modal>
