<script>
  import { onMount } from "svelte";
  import DashboardLayout from "$lib/shared/components/layouts/DashboardLayout.svelte";

  let { children } = $props();
  let authorized = $state(false);

  onMount(() => {
    let active = true;
    const controller = new AbortController();
    const timeoutId = setTimeout(() => controller.abort(), 5000);

    fetch("/api/auth/status", {
      cache: "no-store",
      signal: controller.signal,
    })
      .then(async (res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const data = await res.json();
        if (!active) return;
        if (data.requireLogin === false || data.authenticated === true) {
          authorized = true;
        } else {
          window.location.replace("/login");
        }
      })
      .catch(() => {
        if (!active) return;
        window.location.replace("/login");
      })
      .finally(() => {
        clearTimeout(timeoutId);
      });

    return () => {
      active = false;
      clearTimeout(timeoutId);
      controller.abort();
    };
  });
</script>

{#if authorized}
  <DashboardLayout>
    {@render children?.()}
  </DashboardLayout>
{:else}
  <div class="min-h-dvh bg-bg lg-app-shell"></div>
{/if}
