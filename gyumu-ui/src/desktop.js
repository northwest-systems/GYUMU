(() => {
  const invoke = action => window.__TAURI_INTERNALS__.invoke("desktop_action", { action });
  const desktop = Object.freeze({
    isDesktop: true,
    minimize: () => invoke("minimize"),
    toggleMaximize: () => invoke("toggle_maximize"),
    startDragging: () => invoke("start_dragging"),
    close: stopBackground => invoke(stopBackground ? "close_stop_all" : "close_keep_background"),
  });
  Object.defineProperty(window, "__GYUMU_DESKTOP__", { value: desktop });

  window.addEventListener("DOMContentLoaded", () => {
    const startup = document.querySelector("#startup-titlebar");
    if (!startup) return;
    startup.addEventListener("mousedown", event => {
      if (event.button === 0 && !event.target.closest("button")) {
        desktop.startDragging().catch(console.error);
      }
    });
    startup.querySelector("button").addEventListener("click", () => {
      desktop.close(false).catch(console.error);
    });
  }, { once: true });
})();
