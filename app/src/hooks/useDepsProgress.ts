import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { DEPS_PROGRESS_EVENT, toErrorMessage } from "../lib/ipc";
import type { DepsProgressEvent } from "../lib/types";

export interface UseDepsProgressResult {
  /** 每个组件最近一条进度事件（组件完成后由面板清理）。 */
  progress: Record<string, DepsProgressEvent>;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 清理某个组件的进度（安装/部署结束后调用，避免残留进度条）。 */
  clear: (componentId: string) => void;
}

/**
 * 监听后端 `deps://progress`（依赖安装/部署进度）。
 *
 * - 组件卸载时调用 `unlisten()`（契约要求），避免重复监听导致进度被处理 N 次；
 * - 监听建立前组件已卸载时也会立即注销（React StrictMode 双挂载安全）；
 * - `onEvent` 通过 ref 转发，监听只建立一次。
 */
export function useDepsProgress(
  onEvent?: (event: DepsProgressEvent) => void,
): UseDepsProgressResult {
  const [progress, setProgress] = useState<Record<string, DepsProgressEvent>>({});
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;

  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let disposed = false;
    let unlisten: UnlistenFn | null = null;

    listen<DepsProgressEvent>(DEPS_PROGRESS_EVENT, (event) => {
      if (disposed) return;
      const payload = event.payload;
      setProgress((current) => ({ ...current, [payload.componentId]: payload }));
      onEventRef.current?.(payload);
    })
      .then((stop) => {
        if (disposed) {
          // 组件在 listen resolve 前已卸载：立即注销，防止泄漏。
          stop();
        } else {
          unlisten = stop;
        }
      })
      .catch((error: unknown) => {
        if (!disposed) setListenError(toErrorMessage(error));
      });

    return () => {
      disposed = true;
      if (unlisten !== null) unlisten();
    };
  }, []);

  const clear = useCallback((componentId: string) => {
    setProgress((current) => {
      if (!(componentId in current)) return current;
      const next = { ...current };
      delete next[componentId];
      return next;
    });
  }, []);

  return { progress, listenError, clear };
}
