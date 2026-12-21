import { useEffect, useReducer } from "react";

const historyChanged = "blushift:capture-history-changed";

/** Receipts can also be published by the daemon, another client or the CLI. */
export function notifyCaptureHistoryChanged() {
  window.dispatchEvent(new Event(historyChanged));
}

/** Refresh visible lists and hints only. Never reload a user's open editor. */
export function useCaptureHistoryRevision(active: boolean) {
  const [revision, refresh] = useReducer((n: number) => n + 1, 0);
  useEffect(() => {
    if (!active) return;
    window.addEventListener(historyChanged, refresh);
    window.addEventListener("focus", refresh);
    return () => {
      window.removeEventListener(historyChanged, refresh);
      window.removeEventListener("focus", refresh);
    };
  }, [active]);
  return revision;
}
