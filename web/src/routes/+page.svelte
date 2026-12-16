<script lang="ts">
  import { onMount } from 'svelte';
  import { goto } from '$app/navigation';
  import { api } from '$lib/api';

  let error = $state<string | null>(null);

  onMount(async () => {
    try {
      const status = await api.authStatus();
      if (!status.requireLogin || status.authenticated) {
        await goto('/dashboard', { replaceState: true });
      } else {
        await goto('/login', { replaceState: true });
      }
    } catch (e) {
      error = e instanceof Error ? e.message : 'Unable to reach 9Router gateway';
    }
  });
</script>

<div class="flex min-h-screen items-center justify-center bg-canvas p-6">
  <div class="w-full max-w-sm rounded-lg border border-border bg-panel p-6 text-center">
    <div class="mx-auto mb-3 flex h-9 w-9 items-center justify-center rounded-md bg-accent/15 font-mono text-sm font-semibold text-accent">
      9R
    </div>
    <h1 class="text-base font-semibold text-ink">9Router Gateway</h1>
    {#if error}
      <p class="mt-2 text-sm text-danger">{error}</p>
      <a
        href="/login"
        class="mt-4 inline-flex items-center justify-center rounded-md bg-accent px-3.5 py-2 text-sm font-medium text-white transition-colors hover:bg-accent-hover"
      >
        Open Login
      </a>
    {:else}
      <p class="mt-2 text-sm text-muted">Connecting to local gateway…</p>
    {/if}
  </div>
</div>
