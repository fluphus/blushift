import { useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { notifyCaptureHistoryChanged } from "../hooks/useCaptureHistoryRevision";
import type { DiscEventTick } from "../hooks/useDiscEvents";
import { createAutomationSession } from "../lib/driveAutomation";
import { useHostCapabilities } from "../lib/hostCapabilities";
import { headlessResolveReview, headlessSettingsGet, headlessSettingsSet, headlessStatus } from "../lib/ipc";
import { useDiscEventsContext } from "./DiscEventsProvider";

export const automation = createAutomationSession({
  get: headlessSettingsGet,
  set: headlessSettingsSet,
  status: headlessStatus,
  resolve: headlessResolveReview,
});

const noSubscription = () => () => undefined;
let handled: DiscEventTick | null = null;
let lastPublishedJob: string | null = null;

export function useDriveAutomation(page: "drive" | "settings") {
  const { loaded, isWebUi, can } = useHostCapabilities();
  // 光驱页等能力表就绪，既不抢启动也不向旧宿主试探命令。设置页保留桌面手动访问。
  const allowed = (loaded || (page === "settings" && !isWebUi)) &&
    can("headless_status") && can("headless_settings_get");
  const state = useSyncExternalStore(allowed ? automation.subscribe : noSubscription, automation.getSnapshot);
  const { latest } = useDiscEventsContext();
  const previous = useRef(latest);
  const [ready, setReady] = useState(false);

  // The rip event precedes the daemon's final move out of _incoming.
  const published = state.status?.lastResult?.jobId;
  useEffect(() => {
    if (!allowed || !published || lastPublishedJob === published) return;
    lastPublishedJob = published;
    notifyCaptureHistoryChanged();
  }, [allowed, published]);

  useLayoutEffect(() => {
    if (!allowed || !latest || handled === latest) return;
    handled = latest;
    if (latest.event.kind !== "updated") automation.invalidate(latest.event.drive);
  }, [allowed, latest]);

  useEffect(() => {
    if (!allowed) return;
    let mounted = true;
    const initialLoad = page === "settings" && previous.current === latest;
    const before = automation.getSnapshot().status;
    previous.current = latest;
    const read = async () => {
      // 另一个入口已响应同一事件时直接复用它的快照。
      if (initialLoad || automation.getSnapshot().status === before) await automation.refresh(initialLoad);
      if (mounted) setReady(true);
    };
    // watcher 先发事件，再调度任务。稍后核对一次，新盘还在倒计时或分析时才会继续刷新。
    const timer = initialLoad ? undefined : window.setTimeout(() => void read(), 200);
    if (initialLoad) void read();
    return () => {
      mounted = false;
      window.clearTimeout(timer);
    };
  }, [allowed, latest, page]);

  return {
    ...state,
    status: allowed && ready ? state.status : null,
    allowed,
    canEdit: allowed && can("headless_settings_set"),
    canResolve: allowed && can("headless_resolve_review"),
  };
}
