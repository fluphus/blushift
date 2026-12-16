import { useCallback, useEffect, useRef, useState } from "react";
import { subscribeDiscProbeProgress } from "../lib/taskEventBus";
import type { DiscProbeEventDto } from "../lib/types";

export interface UseDiscProbeProgressResult {
  /** 最近一条合法探测事件（null = 尚未收到）。 */
  event: DiscProbeEventDto | null;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 清空最近事件（开始新探测时调用，避免旧事件串台）。 */
  reset: () => void;
}

/**
 * 监听后端 `discprobe://event`（R61：标题探测实时进度/HK/耗时）。
 *
 * - 事件通道由 `lib/taskEventBus.ts` 统一建立**唯一** Tauri `listen`（引用计数、StrictMode
 *   双挂载安全）；本 hook 只订阅总线已验证事件，与 `GlobalTaskMonitor` 等页面同挂载时
 *   不会重复监听/重复校验；
 * - 卸载时退订（最后一个订阅者退出时总线注销 Tauri 监听）；
 * - payload 运行时校验在总线内完成（未知 phase/坏字段丢弃）；
 * - `onEvent` 通过 ref 转发（订阅只建立一次）。
 */
export function useDiscProbeProgress(
  onEvent?: (event: DiscProbeEventDto) => void,
): UseDiscProbeProgressResult {
  const [event, setEvent] = useState<DiscProbeEventDto | null>(null);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;

  useEffect(() => {
    let disposed = false;
    const unsubscribe = subscribeDiscProbeProgress(
      (incoming) => {
        if (disposed) return;
        setEvent(incoming);
        onEventRef.current?.(incoming);
      },
      (message) => {
        if (!disposed) setListenError(message);
      },
    );

    return () => {
      disposed = true;
      unsubscribe();
    };
  }, []);

  const reset = useCallback(() => setEvent(null), []);

  return { event, listenError, reset };
}
