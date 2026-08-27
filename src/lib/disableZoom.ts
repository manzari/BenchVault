// Webview zoom (ctrl+wheel, ctrl +/-/0, pinch) breaks the layout — block it.
export function disableZoom() {
  window.addEventListener(
    "wheel",
    (e) => {
      if (e.ctrlKey || e.metaKey) e.preventDefault();
    },
    { passive: false },
  );

  window.addEventListener(
    "keydown",
    (e) => {
      if (!(e.ctrlKey || e.metaKey)) return;
      if (["+", "-", "=", "_", "0"].includes(e.key)) e.preventDefault();
    },
    { passive: false },
  );

  for (const type of ["gesturestart", "gesturechange", "gestureend"]) {
    window.addEventListener(type, (e) => e.preventDefault(), { passive: false });
  }
}
