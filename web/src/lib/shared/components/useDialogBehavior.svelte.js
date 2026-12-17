// Shared dialog behavior: Escape, focus trap/restore and scroll lock
// (reference: src/shared/components/Modal.js#useDialogBehavior).
export function useDialogBehavior(getState) {
  $effect(() => {
    const { isOpen, onClose, panel } = getState();
    if (!isOpen || !panel) return;
    const previouslyFocused = document.activeElement;
    const wasLocked = document.documentElement.classList.contains("lg-scroll-locked");
    const bodyOverflow = document.body.style.overflow;
    const scrollRegion = document.querySelector(".lg-scroll-region");
    const regionOverflow = scrollRegion?.style.overflow;

    document.body.style.overflow = "hidden";
    document.documentElement.classList.add("lg-scroll-locked");
    if (scrollRegion) scrollRegion.style.overflow = "hidden";

    const selector =
      'a[href], button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';
    const getFocusable = () =>
      Array.from(panel?.querySelectorAll(selector) || []).filter(
        (el) => el.getClientRects().length > 0
      );

    const focusFirst = () => {
      const first = getFocusable()[0];
      if (first) first.focus();
      else panel?.focus();
    };
    const timer = window.setTimeout(focusFirst, 0);

    const handleKeyDown = (event) => {
      // A nested picker/confirmation owns Escape and Tab until it closes.
      if (panel?.inert) return;
      if (event.key === "Escape") {
        event.preventDefault();
        onClose?.();
        return;
      }
      if (event.key !== "Tab") return;

      const items = getFocusable();
      if (!items.length) {
        event.preventDefault();
        panel?.focus();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (!panel?.contains(document.activeElement)) {
        event.preventDefault();
        first.focus();
      } else if (
        event.shiftKey &&
        (document.activeElement === first || document.activeElement === panel)
      ) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first.focus();
      }
    };

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener("keydown", handleKeyDown);
      document.body.style.overflow = bodyOverflow;
      if (!wasLocked) document.documentElement.classList.remove("lg-scroll-locked");
      if (scrollRegion) scrollRegion.style.overflow = regionOverflow || "";
      if (previouslyFocused instanceof HTMLElement) previouslyFocused.focus();
    };
  });
}
