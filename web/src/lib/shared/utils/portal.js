// Tiny DOM portal action mirroring React `createPortal(..., document.body)`.
export function portal(node) {
  if (typeof document !== "undefined") {
    document.body.appendChild(node);
  }
  return {
    destroy() {
      node.remove();
    },
  };
}
