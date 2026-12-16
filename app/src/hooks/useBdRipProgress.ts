import { useCallback, useEffect, useRef, useState } from "react";
import { subscribeBdRipProgress } from "../lib/taskEventBus";
import type { BdRipEventDto } from "../lib/types";

export interface UseBdRipProgressResult {
  /** 最近一条合法事件（null = 尚未收到）。 */
  event: BdRipEventDto | null;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 清空最近事件（开始新任务时调用，避免旧事件串台）。 */
  reset: () => void;
}

/**
 * 监听后端 `bdrip://event`（BD/DVD 抓取进度）。
 *
 * - 事件通道由 `lib/taskEventBus.ts` 统一建立**唯一** Tauri `listen`（引用计数、StrictMode
 *   双挂载安全）；本 hook 只订阅总线已验证事件，与 `GlobalTaskMonitor` 等页面同挂载时
 *   不会重复监听/重复校验；
 * - 卸载时退订（最后一个订阅者退出时总线注销 Tauri 监听）；
 * - payload 运行时校验在总线内完成（未知 phase/坏字段直接丢弃，不污染 UI 状态）；
 * - **R63 Major 8**：传入 `expectedJobId` 时，旧任务迟到事件在写 `event` state 之前就被
 *   `jobId` 过滤丢弃（旧实现先 setEvent 再交给 onEvent，旧任务事件会污染进度条）；
 *   `expectedJobId = null` 表示当前未知（页面重挂/事件先于 invoke 返回），照常接收以便接管；
 * - `onEvent` 通过 ref 转发（订阅只建立一次）。
 */
export function useBdRipProgress(
  onEvent?: (event: BdRipEventDto) => void,
  expectedJobId: string | null = null,
): UseBdRipProgressResult {
  const [event, setEvent] = useState<BdRipEventDto | null>(null);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;
  const expectedJobIdRef = useRef<string | null>(expectedJobId);
  expectedJobIdRef.current = expectedJobId;

  useEffect(() => {
    let disposed = false;
    const unsubscribe = subscribeBdRipProgress(
      (incoming) => {
        if (disposed) return;
        const expected = expectedJobIdRef.current;
        if (expected !== null && incoming.jobId !== expected) return;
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
