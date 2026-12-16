import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { THUMBNAIL_EVENT, toErrorMessage } from "../lib/ipc";
import type { TitleThumbnailEventDto, TitleThumbnailFrameDto } from "../lib/types";

/** 运行时校验 payload（事件来自后端，坏 payload 不进入状态）。 */
function isThumbnailFrame(value: unknown): value is TitleThumbnailFrameDto {
  if (typeof value !== "object" || value === null) return false;
  const frame = value as Record<string, unknown>;
  return (
    typeof frame.titleId === "number" &&
    Number.isFinite(frame.titleId) &&
    typeof frame.positionSeconds === "number" &&
    Number.isFinite(frame.positionSeconds) &&
    (frame.dataUrl === null || typeof frame.dataUrl === "string") &&
    (frame.mime === null || typeof frame.mime === "string") &&
    (frame.cachePath === null || typeof frame.cachePath === "string") &&
    typeof frame.cached === "boolean" &&
    (frame.error === null || typeof frame.error === "string")
  );
}

function isThumbnailEvent(value: unknown): value is TitleThumbnailEventDto {
  if (typeof value !== "object" || value === null) return false;
  const event = value as Record<string, unknown>;
  return (
    typeof event.batchId === "string" &&
    typeof event.index === "number" &&
    Number.isFinite(event.index) &&
    typeof event.total === "number" &&
    Number.isFinite(event.total) &&
    isThumbnailFrame(event.frame)
  );
}

export interface UseTitleThumbnailProgressResult {
  /** 最近一条合法事件（null = 尚未收到）。 */
  event: TitleThumbnailEventDto | null;
  /** 事件监听建立失败的原因（null = 正常）。 */
  listenError: string | null;
  /** 清空最近事件（开始新批次/取消后调用，避免旧事件串台）。 */
  reset: () => void;
}

/**
 * 监听后端 `thumb://event`（R110：标题缩略图逐帧进度）。
 *
 * - 组件卸载时 unlisten（StrictMode 双挂载安全）；
 * - payload 运行时校验（坏字段丢弃，不污染 UI 状态）；
 * - `onEvent` 通过 ref 转发（监听只建立一次）；调用方用 `expectedBatchId` 行为自行过滤
 *   （批次 id 在 invoke 返回前未知，页面先收事件、后拿到 id 的窗口很常见）。
 */
export function useTitleThumbnailProgress(
  onEvent?: (event: TitleThumbnailEventDto) => void,
): UseTitleThumbnailProgressResult {
  const [event, setEvent] = useState<TitleThumbnailEventDto | null>(null);
  const [listenError, setListenError] = useState<string | null>(null);
  const onEventRef = useRef(onEvent);
  onEventRef.current = onEvent;

  useEffect(() => {
    if (typeof window !== "undefined" && !("__TAURI_INTERNALS__" in window)) {
      return;
    }
    let disposed = false;
    let unlisten: UnlistenFn | null = null;

    listen<unknown>(THUMBNAIL_EVENT, (incoming) => {
      if (disposed) return;
      const payload = incoming.payload;
      if (!isThumbnailEvent(payload)) return;
      setEvent(payload);
      onEventRef.current?.(payload);
    })
      .then((stop) => {
        if (disposed) {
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

  const reset = useCallback(() => setEvent(null), []);

  return { event, listenError, reset };
}
