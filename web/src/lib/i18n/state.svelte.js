// Reactive i18n revision signal tracked by Svelte 5 templates and $derived
// expressions whenever `translate()` or `getCurrentLocale()` is called.
let revision = $state(0);

export function getI18nRevision() {
  return revision;
}

export function bumpI18nRevision() {
  revision += 1;
}
