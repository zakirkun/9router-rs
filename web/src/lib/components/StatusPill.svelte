<script lang="ts">
  import { i18n } from '$lib/stores/i18n.svelte';

  let {
    status,
    label = '',
    pulse = false
  }: {
    status: 'operational' | 'cooldown' | 'degraded' | 'partial' | 'catalog' | 'unconfigured' | string;
    label?: string;
    pulse?: boolean;
  } = $props();

  let pillClass = $derived.by(() => {
    switch (status) {
      case 'operational':
      case 'active':
      case 'ok':
        return 'pill-operational';
      case 'cooldown':
      case 'partial':
        return 'pill-cooldown';
      case 'degraded':
      case 'error':
      case 'unavailable':
        return 'pill-degraded';
      case 'combo':
        return 'pill-combo';
      default:
        return 'pill-neutral';
    }
  });

  let dotClass = $derived.by(() => {
    switch (status) {
      case 'operational':
      case 'active':
      case 'ok':
        return 'bg-success';
      case 'cooldown':
      case 'partial':
        return 'bg-warning';
      case 'degraded':
      case 'error':
      case 'unavailable':
        return 'bg-danger';
      case 'combo':
        return 'bg-combo';
      default:
        return 'bg-subtle';
    }
  });

  let displayText = $derived.by(() => {
    if (label) return label;
    switch (status) {
      case 'operational':
      case 'active':
        return i18n.t('status.operational');
      case 'cooldown':
        return i18n.t('status.cooldown');
      case 'partial':
        return i18n.t('status.partial');
      case 'degraded':
      case 'error':
      case 'unavailable':
        return i18n.t('status.degraded');
      case 'unconfigured':
        return i18n.t('status.unconfigured');
      case 'catalog':
        return i18n.t('status.catalog');
      default:
        return status;
    }
  });
</script>

<span class="pill {pillClass}">
  <span class="h-1.5 w-1.5 shrink-0 rounded-full {dotClass}" class:signal-live={pulse}></span>
  <span>{displayText}</span>
</span>
