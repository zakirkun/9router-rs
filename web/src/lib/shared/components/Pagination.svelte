<script>
  import { cn } from "$lib/shared/utils/cn";
  import Button from "./Button.svelte";

  let {
    currentPage = 1,
    pageSize = 20,
    totalItems = 0,
    onPageChange = undefined,
    onPageSizeChange = undefined,
    class: className = undefined,
    className: classNameProp = undefined,
  } = $props();

  const totalPages = $derived(Math.ceil(totalItems / pageSize));
  const startItem = $derived(totalItems > 0 ? (currentPage - 1) * pageSize + 1 : 0);
  const endItem = $derived(Math.min(currentPage * pageSize, totalItems));

  const pageNumbers = $derived.by(() => {
    const pages = [];
    const showMax = 5;

    let start = Math.max(1, currentPage - 2);
    let end = Math.min(totalPages, start + showMax - 1);

    if (end - start + 1 < showMax) {
      start = Math.max(1, end - showMax + 1);
    }

    for (let i = start; i <= end; i++) {
      pages.push(i);
    }
    return pages;
  });
</script>

<div
  class={cn(
    "flex flex-col sm:flex-row items-center justify-between gap-4 py-4 px-2",
    className,
    classNameProp
  )}
>
  <!-- Info text -->
  {#if totalItems > 0}
    <div class="text-sm text-text-muted">
      Showing <span class="font-medium text-text-main">{startItem}</span> to{" "}
      <span class="font-medium text-text-main">{endItem}</span> of{" "}
      <span class="font-medium text-text-main">{totalItems}</span> results
    </div>
  {/if}

  <div class="flex flex-wrap items-center justify-center gap-2 sm:gap-4">
    <!-- Page size selector -->
    {#if onPageSizeChange}
      <div class="flex items-center gap-2">
        <span class="text-sm text-text-muted">Rows:</span>
        <select
          aria-label="Rows per page"
          value={pageSize}
          onchange={(e) => onPageSizeChange(Number(e.target.value))}
          class={cn(
            "h-9 px-3 rounded-full lg-inset",
            "text-sm text-text-main focus:outline-none focus:ring-2 focus:ring-primary/20",
            "cursor-pointer"
          )}
          style="color-scheme: auto"
        >
          {#each [10, 20, 50] as size (size)}
            <option value={size}>{size}</option>
          {/each}
        </select>
      </div>
    {/if}

    {#if totalPages > 1}
      <div class="flex items-center gap-1">
        <Button
          variant="outline"
          size="sm"
          aria-label="Previous page"
          onClick={() => onPageChange?.(currentPage - 1)}
          disabled={currentPage === 1}
          className="w-9 px-0"
        >
          <span aria-hidden="true" class="material-symbols-outlined text-[18px]">chevron_left</span>
        </Button>

        {#if pageNumbers[0] > 1}
          <Button
            variant="ghost"
            size="sm"
            onClick={() => onPageChange?.(1)}
            className="w-9 px-0 hidden sm:inline-flex"
          >
            1
          </Button>
          {#if pageNumbers[0] > 2}
            <span class="text-text-muted px-1 hidden sm:inline">...</span>
          {/if}
        {/if}

        {#each pageNumbers as p (p)}
          <Button
            variant={currentPage === p ? "primary" : "ghost"}
            size="sm"
            aria-current={currentPage === p ? "page" : undefined}
            onClick={() => onPageChange?.(p)}
            className={cn(
              "w-9 px-0",
              currentPage === p ? "inline-flex" : "hidden sm:inline-flex"
            )}
          >
            {p}
          </Button>
        {/each}

        {#if pageNumbers[pageNumbers.length - 1] < totalPages}
          {#if pageNumbers[pageNumbers.length - 1] < totalPages - 1}
            <span class="text-text-muted px-1 hidden sm:inline">...</span>
          {/if}
          <Button
            variant="ghost"
            size="sm"
            onClick={() => onPageChange?.(totalPages)}
            className="w-9 px-0 hidden sm:inline-flex"
          >
            {totalPages}
          </Button>
        {/if}

        <Button
          variant="outline"
          size="sm"
          aria-label="Next page"
          onClick={() => onPageChange?.(currentPage + 1)}
          disabled={currentPage === totalPages}
          className="w-9 px-0"
        >
          <span class="material-symbols-outlined text-[18px]">chevron_right</span>
        </Button>
      </div>
    {/if}
  </div>
</div>
