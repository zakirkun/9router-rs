<script>
  import NineRemotePromoModal from "./NineRemotePromoModal.svelte";

  let isOpen = $state(false);
</script>

<button
  type="button"
  onclick={() => (isOpen = true)}
  class="relative flex items-center gap-1.5 px-2.5 py-1.5 rounded-lg transition-all text-text-muted hover:text-text-main hover:bg-black/5 dark:hover:bg-white/5"
  title="9Remote"
>
  <span class="material-symbols-outlined text-[18px]">computer</span>
  <span class="text-xs font-medium">Remote</span>
</button>

<NineRemotePromoModal {isOpen} onClose={() => (isOpen = false)} />
