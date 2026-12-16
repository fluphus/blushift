import { useCallback, useEffect, useRef, useState } from "react";
import { subscribeCdProgress } from "../lib/taskEventBus";
import type { CdProgressEventDto } from "../lib/types";

export interface UseCdProgressResult {
  /**
   * 最近一条合法事件（null = 尚未收到**或调用方传入了 `onEvent`**）。
   *
   * R63 Nit 9：传入 `onEvent` 时本字段恒为 `null`（事件只经回调转发，避免双倍重渲染与
   * 旧任务事件污染）；仅未提供 `onEvent` 的调用方才依赖本 state。
   */
  event: CdProgressEventDto | null;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 清空最近事件（开始新任务时调用，避免旧事件串台）。 */
  reset: () => void;
}

/**
 * 监听后端 `cd://event`（CD 抓轨进度）。
 *
 * - 事件通道由 `lib/taskEventBus.ts` 统一建立**唯一** Tauri `listen`（引用计数、StrictMode
 *   双挂载安全）；本 hook 只订阅总线已验证事件，与 `GlobalTaskMonitor` 等页面同挂载时
 *   不会重复监听/重复校验；
 * - 卸载时退订（最后一个订阅者退出时总线注销 Tauri 监听）；
 * - payload 运行时校验在总线内完成（未知 phase/坏字段直接丢弃，不污染 UI 状态）；
 * - `onEvent` 通过 ref 转发（订阅只建立一次）。
 */
export function useCdProgress(
  onEvent?: (event: CdProgressEventDto) => void,
): UseCdProgressResult {
  const [event, setEvent] = useState<CdProgressEventDto | null>(null);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;

  useEffect(() => {
    let disposed = false;
    const unsubscribe = subscribeCdProgress(
      (incoming) => {
        if (disposed) return;
        // R60 Minor 11：调用方已通过 `onEvent` 消费事件时不再写内部 state（旧实现每条事件
        // 都 `setEvent`，导致 CdPanel 双倍重渲染；被 jobId 过滤的旧任务事件也会触发）。
        if (onEventRef.current !== undefined) {
          onEventRef.current(incoming);
        } else {
          setEvent(incoming);
        }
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
