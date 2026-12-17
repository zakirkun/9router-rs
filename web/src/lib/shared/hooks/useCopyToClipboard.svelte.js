import { onDestroy } from "svelte";

/**
 * Hook for copy to clipboard with feedback
 * @param {number} resetDelay - Time in ms before resetting copied state (default: 2000)
 */
export function useCopyToClipboard(resetDelay = 2000) {
  let copied = $state(null);
  let timeoutId = null;

  function copy(text, id = "default") {
    const write = async () => {
      if (navigator?.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
      } else {
        const textarea = document.createElement("textarea");
        textarea.value = text;
        textarea.style.position = "fixed";
        textarea.style.opacity = "0";
        document.body.appendChild(textarea);
        textarea.select();
        document.execCommand("copy");
        document.body.removeChild(textarea);
      }
    };
    write();
    copied = id;

    if (timeoutId) {
      clearTimeout(timeoutId);
    }

    timeoutId = setTimeout(() => {
      copied = null;
    }, resetDelay);
  }

  onDestroy(() => {
    if (timeoutId) clearTimeout(timeoutId);
  });

  return {
    get copied() {
      return copied;
    },
    copy,
  };
}
