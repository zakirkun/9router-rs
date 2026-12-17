<script lang="ts">
  let { size = 28 }: { size?: number } = $props();
</script>

<span
  class="inline-flex shrink-0 items-center justify-center rounded-lg bg-accent text-accent-ink"
  style="width: {size}px; height: {size}px;"
  aria-hidden="true"
>
  <svg
    width={Math.round(size * 0.68)}
    height={Math.round(size * 0.68)}
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="2.1"
    stroke-linecap="round"
    stroke-linejoin="round"
  >
    <circle cx="8" cy="8.5" r="3.25" />
    <path d="M11.25 8.5H20" />
    <path d="M17.25 5.75L20 8.5l-2.75 2.75" />
    <path d="M4.75 16.5H20" />
    <circle cx="15.5" cy="16.5" r="1.75" fill="currentColor" stroke="none" />
  </svg>
</span>
