import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { PLAYER_EVENT, toErrorMessage } from "../lib/ipc";
import type { PlayerEvent } from "../lib/types";

export interface PlayerEventEntry {
  id: number;
  at: Date;
  event: PlayerEvent;
}

/** 事件日志保留条数（只做最近事件展示，避免无限增长）。 */
const MAX_EVENTS = 30;
let nextEntryId = 1;

export interface UsePlayerEventsResult {
  entries: PlayerEventEntry[];
  listenError: string | null;
  clearEntries: () => void;
  dismissListenError: () => void;
  /**
   * R87 W-StopEndFile：追加一条**本地合成**事件到事件日志（不经过后端监听）。
   *
   * 仅用于补记「用户主动停止」的 `endFile(reason=stop)`：后端 `player_stop` 会先停事件转发
   * 线程再 quit，mpv 原生 `end-file` 可能无法转发，日志只剩 `exit`。该事件带 `local: true`
   * 标记，UI 会标注「本地补记」，不得当作 mpv 实际事件使用。
   */
  appendLocalEvent: (event: PlayerEvent) => void;
}

/**
 * 监听后端 `player://event`（`@tauri-apps/api/event`）。
 *
 * - 组件卸载时调用 `unlisten()`（契约 §6 要求），避免重复监听导致事件被处理 N 次；
 * - 监听建立前组件已卸载时也会立即注销（StrictMode 双挂载安全）；
 * - `onEvent` 通过 ref 转发，监听只建立一次。
 */
export function usePlayerEvents(onEvent?: (event: PlayerEvent) => void): UsePlayerEventsResult {
  const [entries, setEntries] = useState<PlayerEventEntry[]>([]);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;

  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let disposed = false;
    let unlisten: UnlistenFn | null = null;

    listen<PlayerEvent>(PLAYER_EVENT, (event) => {
      if (disposed) return;
      const payload = event.payload;
      setEntries((current) =>
        [{ id: nextEntryId++, at: new Date(), event: payload }, ...current].slice(0, MAX_EVENTS),
      );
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

  const clearEntries = useCallback(() => setEntries([]), []);
  const dismissListenError = useCallback(() => setListenError(null), []);
  const appendLocalEvent = useCallback((event: PlayerEvent) => {
    // 与真实事件共用同一日志与 30 条上限；id 单调递增保证稳定 key。
    setEntries((current) =>
      [{ id: nextEntryId++, at: new Date(), event }, ...current].slice(0, MAX_EVENTS),
    );
  }, []);

  return { entries, listenError, clearEntries, dismissListenError, appendLocalEvent };
}
